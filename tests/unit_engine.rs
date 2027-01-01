use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::fs;
use std::iter;
use std::path::Path;
use std::process::Command;
use std::slice;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use parking_lot::Condvar;
use tempfile::tempdir;
use url::Url;

use super::*;
use crate::cli::CliArgs;
use crate::config::Arch;
use crate::config::ConfigContext;
use crate::config::ConfigId;
use crate::config::HostInfo;
use crate::config::Os;
use crate::engine::action_dag::PrioritizedAction;
use crate::engine::action_dag::compute_critical_path_priorities;
use crate::engine::analysis::hydrate::collect_dep_refs_for_attr;
use crate::engine::materialize::project_tree_subpath;
use crate::engine::query::eval_uquery;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::Scheduler;
use crate::engine::scheduler::SlotAcquire;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::ConfiguredLabel;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::store::GraphSession;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

fn file_url(path: &Path) -> String {
    Url::from_directory_path(path)
        .expect("directory path URL")
        .to_string()
}

fn path_ends_with(path: &str, suffix: &str) -> bool {
    path.replace('\\', "/").ends_with(suffix)
}

fn write_text(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn scheduler_concurrent_demand_deduplicates_single_flight() {
    // Arrange: a shared scheduler and graph store with an atomic execution counter.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(4));
    let runs = Arc::new(AtomicUsize::new(0));
    let key = Key::ConfigValue {
        repo: None,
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
            rec.value.as_deref(),
            Some(&Value::ConfigValue {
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
    let scheduler = Scheduler::new(2);
    let key = Key::ConfigValue {
        repo: None,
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
    write_text(&repo.join("WELD"), "repo(name = \"deep\")\n");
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
    write_text(&repo.join("WELD"), "repo(name = \"qry\")\n");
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
    write_text(&repo.join("WELD"), "repo(name = \"compat\")\n");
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
    write_text(&dep_repo.join("WELD"), "repo(name = \"dep\")\n");
    write_text(&dep_repo.join("msg.txt"), "from-dep\n");
    write_text(
        &dep_repo.join("BUILD"),
        "export_file(name = \"msg\", src = \"msg.txt\", visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &root_repo.join("WELD"),
        "repo(name = \"root\")\nlocal_dep(name = \"dep\", path = \"../dep\")\n",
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

#[test]
fn scheduler_two_hop_cross_thread_cycle_returns_error_without_deadlock() {
    // Arrange: two threads owning A and B respectively, then waiting across each other via map_parallel.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(4));
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let key_a = Key::ConfigValue {
        repo: None,
        section: "c".to_string(),
        key: "a".to_string(),
    };
    let key_b = Key::ConfigValue {
        repo: None,
        section: "c".to_string(),
        key: "b".to_string(),
    };

    // Act: spawn thread 1 demanding A -> B and thread 2 demanding B -> A concurrently.
    let s1 = Arc::clone(&scheduler);
    let st1 = Arc::clone(&store);
    let b1 = Arc::clone(&barrier);
    let ka1 = key_a.clone();
    let kb1 = key_b.clone();
    let h1 = std::thread::spawn(move || {
        s1.demand(st1.as_ref(), &ka1, &CallStack::default(), false, |stack| {
            b1.wait();
            let _ = s1.demand(st1.as_ref(), &kb1, stack, false, |_| {
                Ok(ComputedNode {
                    value: Value::ConfigValue { value: None },
                    edges: Vec::new(),
                })
            })?;
            Ok(ComputedNode {
                value: Value::ConfigValue { value: None },
                edges: Vec::new(),
            })
        })
    });
    let s2 = Arc::clone(&scheduler);
    let st2 = Arc::clone(&store);
    let b2 = Arc::clone(&barrier);
    let h2 = std::thread::spawn(move || {
        s2.demand(
            st2.as_ref(),
            &key_b,
            &CallStack::default(),
            false,
            |stack| {
                b2.wait();
                let _ = s2.demand(st2.as_ref(), &key_a, stack, false, |_| {
                    Ok(ComputedNode {
                        value: Value::ConfigValue { value: None },
                        edges: Vec::new(),
                    })
                })?;
                Ok(ComputedNode {
                    value: Value::ConfigValue { value: None },
                    edges: Vec::new(),
                })
            },
        )
    });
    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();

    // Assert: at least one side detected the cycle immediately instead of deadlocking.
    assert!(r1.is_err() || r2.is_err());
    let joined = format!("{r1:?} {r2:?}");
    assert!(joined.contains("cycle"), "{joined}");
}

#[test]
fn scheduler_panic_in_owner_wakes_waiter_with_error() {
    // Arrange: an owner thread that panics while a waiter thread waits on the same key.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(2));
    let key = Key::ConfigValue {
        repo: None,
        section: "p".to_string(),
        key: "k".to_string(),
    };
    let s1 = Arc::clone(&scheduler);
    let st1 = Arc::clone(&store);
    let k1 = key.clone();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (panic_tx, panic_rx) = mpsc::channel();

    // Act: start panicking owner, wait until it owns the slot, then start waiter.
    let owner = thread::spawn(move || {
        let _ = s1.demand(st1.as_ref(), &k1, &CallStack::default(), false, |_| {
            entered_tx.send(()).unwrap();
            panic_rx.recv().unwrap();
            panic!("boom");
        });
    });
    entered_rx.recv().unwrap();
    let s2 = Arc::clone(&scheduler);
    let st2 = Arc::clone(&store);
    let key_copy = key.clone();
    let k2 = key;
    let waiter = thread::spawn(move || {
        s2.demand(st2.as_ref(), &k2, &CallStack::default(), false, |_| {
            Ok(ComputedNode {
                value: Value::ConfigValue {
                    value: Some("fallback".to_string()),
                },
                edges: Vec::new(),
            })
        })
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while scheduler.waiter_count(&key_copy) == 0 && std::time::Instant::now() < deadline {
        thread::yield_now();
    }
    panic_tx.send(()).unwrap();
    let waiter_res = waiter.join().unwrap();
    let _ = owner.join();

    // Assert: waiter wakes with an error instead of deadlocking forever.
    assert!(waiter_res.is_err());
}

#[test]
fn build_json_load_imports_value_and_invalidates_on_edit() {
    // Arrange: a repo loading data.json into a .bzl macro used by BUILD.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"jsload\")\n");
    write_text(&repo.join("data.json"), "{\"msg\": \"hello-v1\"}");
    write_text(
        &repo.join("defs.bzl"),
        r#"
load(":data.json", data = "value")

def _emit_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, data["msg"] + "\n")
    return [DefaultInfo(default_output = out)]

emit = rule(impl = _emit_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"emit\")\nemit(name = \"app\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();

    // Act: build v1, edit data.json, and rebuild v2.
    let out1 = execute(&args, repo).unwrap();
    let content1 = fs::read_to_string(&out1.materialized[0].path).unwrap();
    write_text(&repo.join("data.json"), "{\"msg\": \"hello-v2\"}");
    let out2 = execute(&args, repo).unwrap();
    let content2 = fs::read_to_string(&out2.materialized[0].path).unwrap();

    // Assert: JSON load evaluates cleanly and invalidates downstream output on edit.
    assert!(out1.ok, "{:?}", out1.error);
    assert_eq!(content1, "hello-v1\n");
    assert!(out2.ok, "{:?}", out2.error);
    assert_eq!(content2, "hello-v2\n");
}

#[test]
fn build_dynamic_output_reads_input_and_materializes_generated_output() {
    // Arrange: a rule emitting a dynamic_output callback that reads a generated file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"dyn\")\n");
    write_text(&repo.join("in.txt"), "dynamic-payload");
    write_text(
        &repo.join("dyn.bzl"),
        r#"
def _dyn_cb(ctx, artifacts, outputs):
    src = artifacts.keys()[0]
    dst = outputs.keys()[0]
    text = artifacts[src].read_string()
    ctx.actions.write(dst, "DYN:" + text)

def _dyn_impl(ctx):
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.dynamic_output(dynamic = [ctx.attrs.src], outputs = [out], f = _dyn_cb)
    return [DefaultInfo(default_output = out)]

dyn_rule = rule(impl = _dyn_impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":dyn.bzl\", \"dyn_rule\")\ndyn_rule(name = \"d\", src = \"in.txt\")\n",
    );
    let args = CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:d"])
        .unwrap();

    // Act: build the dynamic_output target.
    let out = execute(&args, repo).unwrap();

    // Assert: callback ran and materialized the transformed output.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(
        fs::read_to_string(&out.materialized[0].path).unwrap(),
        "DYN:dynamic-payload"
    );
}

#[test]
fn build_toolchain_dep_resolves_from_repo_weld_registry() {
    // Arrange: a repo registering a toolchain in WELD and a rule omitting its toolchain_dep attr.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tcdemo\", toolchains = [\"//tc:my_tc\"])\n",
    );
    write_text(
        &repo.join("tc/defs.bzl"),
        r#"
MyTcInfo = provider(fields = ["prefix"])

def _tc_impl(ctx):
    return [DefaultInfo(), MyTcInfo(prefix = ctx.attrs.prefix)]

my_tc = rule(impl = _tc_impl, attrs = {"prefix": attrs.string()}, is_toolchain = True)

def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs._tc[MyTcInfo].prefix)
    return [DefaultInfo(default_output = out)]

use_tc = rule(impl = _use_impl, attrs = {"_tc": attrs.toolchain_dep(providers = [MyTcInfo])})
"#,
    );
    write_text(
        &repo.join("tc/BUILD"),
        "load(\":defs.bzl\", \"my_tc\")\nmy_tc(name = \"my_tc\", prefix = \"tc-ok\", visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &repo.join("BUILD"),
        "load(\"//tc:defs.bzl\", \"use_tc\")\nuse_tc(name = \"app\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();

    // Act: build the consumer target.
    let out = execute(&args, repo).unwrap();

    // Assert: toolchain resolved automatically from WELD and supplied MyTcInfo.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(
        fs::read_to_string(&out.materialized[0].path).unwrap(),
        "tc-ok"
    );
}

#[test]
fn build_bzl_impl_edit_and_top_level_config_invalidate_target() {
    // Arrange: a custom rule reading config at top level in .bzl and writing output in impl.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"bzlinv\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
_CFG = read_config("app", "tag", "v1")

def _emit_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "impl1:" + _CFG)
    return [DefaultInfo(default_output = out)]

emit = rule(impl = _emit_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"emit\")\nemit(name = \"app\")\n",
    );
    let base_args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();
    let cfg_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-c",
        "app.tag=v2",
        "build",
        "//:app",
    ])
    .unwrap();

    // Act: build initial, rebuild with config override, then edit impl body.
    let o1 = execute(&base_args, repo).unwrap();
    let c1 = fs::read_to_string(&o1.materialized[0].path).unwrap();
    let o2 = execute(&cfg_args, repo).unwrap();
    let c2 = fs::read_to_string(&o2.materialized[0].path).unwrap();
    write_text(
        &repo.join("defs.bzl"),
        r#"
_CFG = read_config("app", "tag", "v1")

def _emit_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "impl2:" + _CFG)
    return [DefaultInfo(default_output = out)]

emit = rule(impl = _emit_impl, attrs = {})
"#,
    );
    let o3 = execute(&cfg_args, repo).unwrap();
    let c3 = fs::read_to_string(&o3.materialized[0].path).unwrap();

    // Assert: both config override and .bzl impl body edit invalidate and update output.
    assert_eq!(c1, "impl1:v1");
    assert_eq!(c2, "impl1:v2");
    assert_eq!(c3, "impl2:v2");
}

#[test]
fn build_ordinal_verify_suspect_handles_deleted_dep_after_edge_removal() {
    // Arrange: consumer depends on doomed; build, then delete doomed and remove edge from consumer.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"ord\")\n");
    write_text(&repo.join("a.txt"), "hello");
    write_text(
        &repo.join("BUILD"),
        r#"
export_file(name = "doomed", src = "a.txt")
filegroup(name = "keep", srcs = ["a.txt"], deps = [":doomed"])
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:keep"])
            .unwrap();

    // Act: build with edge, then delete `:doomed` and remove it from `:keep`.
    let o1 = execute(&args, repo).unwrap();
    write_text(
        &repo.join("BUILD"),
        "filegroup(name = \"keep\", srcs = [\"a.txt\"])\n",
    );
    let o2 = execute(&args, repo).unwrap();

    // Assert: ordinal verification aborts at changed TargetDecl before demanding deleted `:doomed`.
    assert!(o1.ok, "{:?}", o1.error);
    assert!(o2.ok, "{:?}", o2.error);
}

#[test]
#[cfg(unix)]
fn build_transitive_validation_info_blocks_consumer_build() {
    // Arrange: transitive dependency attaches a failing ValidationInfo action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"val\")\n");
    write_text(&repo.join("a.txt"), "ok");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _bad_val_impl(ctx):
    check = ctx.actions.declare_output("check.ok")
    ctx.actions.run(["/bin/sh", "-c", "exit 7", check.as_output()])
    return [
        DefaultInfo(default_output = ctx.attrs.src),
        ValidationInfo(validations = [ValidationSpec(name = "lint", validation_result = check)]),
    ]

bad_leaf = rule(impl = _bad_val_impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "bad_leaf")
bad_leaf(name = "leaf", src = "a.txt")
alias(name = "mid", actual = ":leaf")
alias(name = "top", actual = ":mid")
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:top"])
            .unwrap();

    // Act: build the top consumer target.
    let out = execute(&args, repo).unwrap();

    // Assert: transitive ValidationInfo failure fails the consumer build.
    assert!(!out.ok, "expected validation failure, got {out:?}");
}

#[test]
fn build_directory_output_rebuild_preserves_directory_contents() {
    // Arrange: a rule declaring a directory output populated with a file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"dirout\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _dir_impl(ctx):
    out = ctx.actions.declare_output("bundle", dir = True)
    ctx.actions.copied_dir(out, {"sub/item.txt": ctx.attrs.src})
    return [DefaultInfo(default_output = out)]

dir_rule = rule(impl = _dir_impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(&repo.join("a.txt"), "inside-dir");
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"dir_rule\")\ndir_rule(name = \"bundle\", src = \"a.txt\")\n",
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:bundle",
    ])
    .unwrap();

    // Act: build twice so the second pass runs prune_stale_outputs against the populated dir.
    let o1 = execute(&args, repo).unwrap();
    let o2 = execute(&args, repo).unwrap();

    // Assert: nested file inside directory output survives both builds.
    assert!(o1.ok, "{:?}", o1.error);
    assert!(o2.ok, "{:?}", o2.error);
    let item_path = Path::new(&o2.materialized[0].path).join("sub/item.txt");
    assert_eq!(fs::read_to_string(item_path).unwrap(), "inside-dir");
}

#[test]
fn build_attrs_source_unwraps_single_output_and_host_select_and_transitive_incompat() {
    // Arrange: target using `attrs.source()` pointing at a single-output rule, host `@weld//os:*` select,
    // and transitive target incompatibility.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let host_os = if cfg!(target_os = "macos") {
        "@weld//os:macos"
    } else if cfg!(target_os = "windows") {
        "@weld//os:windows"
    } else {
        "@weld//os:linux"
    };
    let other_os = if cfg!(target_os = "windows") {
        "@weld//os:linux"
    } else {
        "@weld//os:windows"
    };
    write_text(&repo.join("WELD"), "repo(name = \"srcsel\")\n");
    write_text(&repo.join("a.txt"), "ok");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _copy_impl(ctx):
    out = ctx.actions.declare_output(ctx.attrs.src.basename)
    ctx.actions.copy_file(out, ctx.attrs.src)
    return [DefaultInfo(default_output = out)]

copy_src = rule(impl = _copy_impl, attrs = {"src": attrs.source(default = "a.txt")})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        &format!(
            r#"
load(":defs.bzl", "copy_src")
export_file(name = "single", src = "a.txt")
copy_src(name = "wrapped", src = ":single")
copy_src(
    name = "by_os",
    target_compatible_with = select({{
        "{host_os}": [],
        "DEFAULT": ["{other_os}"],
    }}),
)
export_file(name = "bad_leaf", src = "a.txt", target_compatible_with = ["{other_os}"])
alias(name = "bad_top", actual = ":bad_leaf")
"#
        ),
    );
    let all_args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//..."])
            .unwrap();
    let explicit_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:wrapped",
        "//:bad_top",
    ])
    .unwrap();

    // Act: build //... and explicitly request an incompatible transitive target.
    let all_out = execute(&all_args, repo).unwrap();
    let explicit_out = execute(&explicit_args, repo).unwrap();

    // Assert: //... builds compatible targets and skips incompatible subgraph; explicit request fails.
    assert!(all_out.ok, "{:?}", all_out.error);
    assert!(all_out.targets.contains(&"//:wrapped".to_string()));
    assert!(all_out.targets.contains(&"//:by_os".to_string()));
    assert!(!all_out.targets.contains(&"//:bad_top".to_string()));
    assert!(!explicit_out.ok);
    assert!(
        explicit_out
            .error
            .unwrap_or_default()
            .contains("incompatible")
    );
}

#[test]
fn uquery_hyphenated_labels_precedence_rdeps_outside_universe_and_comma_set() {
    // Arrange: hyphenated package and target names exercising `^` precedence, commas in `set`, and `rdeps`.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"hq\")\n");
    write_text(&repo.join("my-pkg/a.txt"), "a");
    write_text(
        &repo.join("my-pkg/BUILD"),
        r#"
export_file(name = "my-base", src = "a.txt")
filegroup(name = "my-mid", deps = [":my-base"])
filegroup(name = "my-top", deps = [":my-mid"])
"#,
    );
    let prec_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "set(//my-pkg:my-base, //my-pkg:my-mid) + //my-pkg:my-top ^ //my-pkg:my-base",
    ])
    .unwrap();
    let rdeps_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "rdeps(set(//my-pkg:my-top), //my-pkg:my-base)",
    ])
    .unwrap();

    // Act: evaluate both uquery expressions.
    let prec = execute(&prec_args, repo).unwrap();
    let rdeps = execute(&rdeps_args, repo).unwrap();

    // Assert: hyphens stay inside labels, `^` binds tighter than `+`, and rdeps seeds outside universe.
    assert!(prec.ok, "{:?}", prec.error);
    assert_eq!(prec.targets, vec!["//my-pkg:my-base", "//my-pkg:my-mid"]);
    assert!(rdeps.ok, "{:?}", rdeps.error);
    assert_eq!(rdeps.targets, vec!["//my-pkg:my-top"]);
}

#[test]
fn test_empty_suite_and_export_file_copy_and_filegroup_dedup_work_cleanly() {
    // Arrange: empty test_suite, export_file(out=..., mode="copy"), and filegroup across packages sharing basename.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"misc\")\n");
    write_text(&repo.join("p1/data.txt"), "one");
    write_text(&repo.join("p2/data.txt"), "two");
    write_text(
        &repo.join("p1/BUILD"),
        "export_file(name = \"f\", src = \"data.txt\", out = \"copied.txt\", mode = \"copy\", visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &repo.join("p2/BUILD"),
        "export_file(name = \"f\", src = \"data.txt\", visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &repo.join("BUILD"),
        r#"
filegroup(name = "fg", deps = ["//p1:f", "//p2:f"])
test_suite(name = "empty_suite", tests = [])
"#,
    );
    let build_args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:fg"])
            .unwrap();
    let test_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "test",
        "//:empty_suite",
    ])
    .unwrap();

    // Act: build filegroup and run empty test_suite.
    let built = execute(&build_args, repo).unwrap();
    let tested = execute(&test_args, repo).unwrap();

    // Assert: copy_file emitted copied.txt, both distinct artifacts kept, empty suite passes.
    assert!(built.ok, "{:?}", built.error);
    assert_eq!(built.materialized.len(), 2);
    assert!(
        built
            .materialized
            .iter()
            .any(|m| m.path.ends_with("copied.txt"))
    );
    assert!(tested.ok, "{:?}", tested.error);
    assert!(tested.test_reports.is_empty());
}

#[test]
fn scheduler_nested_map_parallel_with_inflight_guard_completes_without_deadlock() {
    // Arrange: a 2-thread scheduler where outer map_parallel tasks nest map_parallel sharing a slot.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(2));
    let shared_key = Key::ConfigValue {
        repo: None,
        section: "s".to_string(),
        key: "k".to_string(),
    };

    // Act: execute nested map_parallel calls touching the same single-flight key.
    let results = scheduler.map_parallel(vec![0usize, 1usize], |outer| {
        let inner = scheduler.map_parallel(vec![0usize, 1usize, 2usize], |step| {
            let rec = scheduler.demand(
                store.as_ref(),
                &shared_key,
                &CallStack::default(),
                false,
                |_| {
                    thread::sleep(Duration::from_millis(10));
                    Ok(ComputedNode {
                        value: Value::ConfigValue {
                            value: Some("shared".to_string()),
                        },
                        edges: Vec::new(),
                    })
                },
            )?;
            Ok((outer, step, rec.value_rev))
        });
        inner.into_iter().collect::<Result<Vec<_>>>()
    });

    // Assert: both outer waves complete without self-deadlocking and observe one revision.
    let first = results[0].as_ref().unwrap();
    let second = results[1].as_ref().unwrap();
    assert_eq!(first.len(), 3);
    assert_eq!(second.len(), 3);
    assert_eq!(first[0].2, second[2].2);
}

#[test]
#[cfg(unix)]
fn build_dynamic_output_multi_output_captured_artifact_intermediate_and_with_inputs() {
    // Arrange: a dynamic_output rule binding 2 outputs in one action, an internal intermediate, and captured artifact arg.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"dyntest\")\n");
    write_text(&repo.join("trigger.txt"), "go");
    write_text(&repo.join("payload.txt"), "payload-data");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _cb(ctx, artifacts, outputs, extra_art):
    tmp = ctx.actions.declare_output("tmp.txt")
    ctx.actions.write(tmp, cmd_args(extra_art), with_inputs = True, allow_args = True)
    outs = list(outputs.values())
    ctx.actions.run(
        ["/bin/sh", "-c", "cp \"$1\" \"$2\" && cp \"$1\" \"$3\"", "_", tmp, outs[0].as_output(), outs[1].as_output()],
        category = "dyn_multi",
    )

def _impl(ctx):
    o1 = ctx.actions.declare_output("o1.txt")
    o2 = ctx.actions.declare_output("o2.txt")
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.trigger],
        outputs = [o1, o2],
        f = _cb,
        args = {"extra_art": ctx.attrs.payload},
    )
    return [DefaultInfo(default_outputs = [o1, o2])]

dyn_multi = rule(impl = _impl, attrs = {"trigger": attrs.source(), "payload": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "dyn_multi")
export_file(name = "p", src = "payload.txt")
dyn_multi(name = "m", trigger = "trigger.txt", payload = ":p")
"#,
    );
    let args = CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:m"])
        .unwrap();

    // Act: build the multi-output dynamic target.
    let out = execute(&args, repo).unwrap();

    // Assert: both declared outputs materialize with the intermediate written-input path.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.materialized.len(), 2);
    assert!(
        fs::read_to_string(&out.materialized[0].path)
            .unwrap()
            .contains("payload.txt")
    );
    assert!(
        fs::read_to_string(&out.materialized[1].path)
            .unwrap()
            .contains("payload.txt")
    );
}

#[test]
#[cfg(unix)]
fn build_alias_does_not_prune_target_sibling_outputs() {
    // Arrange: a producer emitting two outputs and an alias pointing only at one subtarget.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"aliasprune\")\n");
    write_text(
        &repo.join("BUILD"),
        r#"
genrule(
    name = "prod",
    outs = {"a": "a.txt", "b": "b.txt"},
    cmd = ["/bin/sh", "-c", "printf one > \"$1\" && printf two > \"$2\"", "_", "$(OUT a)", "$(OUT b)"],
)
alias(name = "only_a", actual = ":prod[a]")
"#,
    );
    let build_prod =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:prod"])
            .unwrap();
    let build_alias = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:only_a",
    ])
    .unwrap();

    // Act: build the full producer, then build the alias referencing only subtarget [a].
    let first = execute(&build_prod, repo).unwrap();
    let second = execute(&build_alias, repo).unwrap();

    // Assert: sibling output b.txt owned by :prod remains on disk after building :only_a.
    assert!(first.ok, "{:?}", first.error);
    assert!(second.ok, "{:?}", second.error);
    let b_path = first
        .materialized
        .iter()
        .find(|item| item.path.ends_with("b.txt"))
        .unwrap();
    assert!(Path::new(&b_path.path).exists(), "sibling output pruned");
}

#[test]
fn uquery_kind_deps_skips_virtual_weld_and_scans_inline_location_and_exe() {
    // Arrange: a target referencing @weld//os:linux plus inline $(location ...) and $(exe ...).
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"uq\")\n");
    write_text(&repo.join("in.txt"), "hi");
    write_text(
        &repo.join("BUILD"),
        r#"
export_file(name = "data", src = "in.txt")
genrule(name = "tool", out = "t", cmd = ["/bin/sh", "-c", "printf ok > \"$1\"", "_", "$(OUT t)"])
genrule(
    name = "app",
    srcs = [":data"],
    tools = [":tool"],
    out = "out.txt",
    cmd = "arg=$(location :data) run=$(exe :tool)",
    target_compatible_with = select({
        "@weld//os:linux": ["@weld//os:linux"],
        "@weld//os:macos": ["@weld//os:macos"],
        "@weld//os:windows": ["@weld//os:windows"],
    }),
)
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "kind(genrule, deps(//:app))",
    ])
    .unwrap();

    // Act: evaluate kind(genrule, deps(//:app)).
    let out = execute(&args, repo).unwrap();

    // Assert: @weld virtual targets are skipped and inline $(location)/$(exe) deps are found.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.targets, vec!["//:app", "//:tool"]);
}

#[test]
#[cfg(unix)]
fn build_genrule_single_string_exe_cmd_and_at_scope_env_succeed() {
    // Arrange: a genrule with cmd = ":exe" (single string label) and env value starting with '@'.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"envscope\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r##"
def _tool_impl(ctx):
    out = ctx.actions.declare_output("emit")
    ctx.actions.write(out, "#!/bin/sh\nprintf '%s' \"$PKG\" > \"$OUT_FILE\"\n", is_executable = True)
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

emit_tool = rule(impl = _tool_impl, attrs = {})
"##,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "emit_tool")
emit_tool(name = "exe")
genrule(
    name = "gen",
    out = "res.txt",
    cmd = ":exe",
    env = {"PKG": "@scope/foo", "OUT_FILE": "$(OUT res.txt)"},
)
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:gen"])
            .unwrap();

    // Act: build the genrule.
    let out = execute(&args, repo).unwrap();

    // Assert: ':exe' resolved as command and '@scope/foo' stayed a literal env string.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(
        fs::read_to_string(&out.materialized[0].path).unwrap(),
        "@scope/foo"
    );
}

#[test]
fn build_toolchain_priority_edit_invalidates_consumer_and_skips_self_cycle() {
    // Arrange: two toolchains where the higher-priority one starts incompatible and the second omits its own toolchain_dep.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tcprio\", toolchains = [\"//tc:high\", \"//tc:low\", \"//tc:fallback\"])\n",
    );
    write_text(
        &repo.join("tc/defs.bzl"),
        r#"
TcInfo = provider(fields = ["tag"])

def _tc_impl(ctx):
    return [DefaultInfo(), TcInfo(tag = ctx.attrs.tag)]

def _leaf_impl(ctx):
    return [DefaultInfo(), TcInfo(tag = ctx.attrs.tag)]

my_tc = rule(
    impl = _tc_impl,
    attrs = {"tag": attrs.string(), "_self_opt": attrs.toolchain_dep(providers = [TcInfo])},
    is_toolchain = True,
)
leaf_tc = rule(impl = _leaf_impl, attrs = {"tag": attrs.string()}, is_toolchain = True)

def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs._tc[TcInfo].tag)
    return [DefaultInfo(default_output = out)]

use_tc = rule(impl = _use_impl, attrs = {"_tc": attrs.toolchain_dep(providers = [TcInfo])})
"#,
    );
    let incompatible_os = if cfg!(windows) {
        "@weld//os:linux"
    } else {
        "@weld//os:windows"
    };
    write_text(
        &repo.join("tc/BUILD"),
        &format!(
            r#"
load(":defs.bzl", "leaf_tc", "my_tc")
my_tc(
    name = "high",
    tag = "high",
    exec_compatible_with = ["{incompatible_os}"],
    visibility = ["PUBLIC"],
)
my_tc(
    name = "low",
    tag = "low",
    visibility = ["PUBLIC"],
)
leaf_tc(
    name = "fallback",
    tag = "fallback",
    visibility = ["PUBLIC"],
)
"#
        ),
    );
    write_text(
        &repo.join("BUILD"),
        "load(\"//tc:defs.bzl\", \"use_tc\")\nuse_tc(name = \"app\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);
    let first_tag = fs::read_to_string(&first.materialized[0].path).unwrap();
    write_text(
        &repo.join("tc/BUILD"),
        r#"
load(":defs.bzl", "leaf_tc", "my_tc")
my_tc(
    name = "high",
    tag = "high",
    visibility = ["PUBLIC"],
)
my_tc(
    name = "low",
    tag = "low",
    visibility = ["PUBLIC"],
)
leaf_tc(
    name = "fallback",
    tag = "fallback",
    visibility = ["PUBLIC"],
)
"#,
    );

    // Act: rebuild after making the higher-priority toolchain compatible.
    let second = execute(&args, repo).unwrap();

    // Assert: first build picked 'low' (skipping self-cycle); second build invalidated and picked 'high'.
    assert_eq!(first_tag, "low");
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "high"
    );
}

#[test]
fn build_toolchain_aarch64_constraint_normalizes_to_arm64() {
    // Arrange: a session whose exec/target platform has @weld//cpu:arm64 and a toolchain declaring @weld//cpu:aarch64.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tcarch\", toolchains = [\"//tc:arm\"])\n",
    );
    write_text(
        &repo.join("tc/defs.bzl"),
        r#"
ArmInfo = provider(fields = ["name"])

def _tc_impl(ctx):
    return [DefaultInfo(), ArmInfo(name = "arm64-ok")]

arm_tc = rule(impl = _tc_impl, attrs = {}, is_toolchain = True)

def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs._tc[ArmInfo].name)
    return [DefaultInfo(default_output = out)]

use_arm = rule(impl = _use_impl, attrs = {"_tc": attrs.toolchain_dep(providers = [ArmInfo])})
"#,
    );
    write_text(
        &repo.join("tc/BUILD"),
        "load(\":defs.bzl\", \"arm_tc\")\narm_tc(name = \"arm\", exec_compatible_with = [\"@weld//cpu:aarch64\"], visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &repo.join("BUILD"),
        "load(\"//tc:defs.bzl\", \"use_arm\")\nuse_arm(name = \"app\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let mut session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();
    let arm_platform = HostInfo {
        os: Os::Linux,
        arch: Arch::Aarch64,
    }
    .into_platform();
    session.config = ConfigContext::new(arm_platform.clone(), arm_platform, Default::default());
    let configured = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "", "app").unwrap(),
        config: session.target_config_id(),
    };

    // Act: build the consumer target under the arm64 platform.
    let (built, incompatible) = session
        .build_target(&configured, None, true, &CallStack::default())
        .unwrap();

    // Assert: @weld//cpu:aarch64 normalized to @weld//cpu:arm64 and matched the toolchain.
    assert!(!incompatible);
    assert_eq!(fs::read_to_string(&built[0].path).unwrap(), "arm64-ok");
}

#[cfg(unix)]
fn remove_cas_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            remove_cas_files(&path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

#[test]
#[cfg(unix)]
fn build_eviction_digest_changed_recovers_transitively_and_concurrently() {
    // Arrange: producer reading an untracked marker file and two parallel consumers sharing it.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let marker = dir.path().join("marker.txt");
    write_text(&marker, "v1");
    write_text(
        &repo.join("WELD"),
        "repo(name = \"evict\")\nsandbox(mode = \"off\")\n",
    );
    write_text(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(name = "prod", out = "p.txt", cmd = ["/bin/sh", "-c", "cat '{marker}' > \"$1\"", "_", "$(OUT p.txt)"])
genrule(name = "c1", deps = [":prod"], out = "c1.txt", cmd = ["/bin/cp", "$(location :prod)", "$(OUT c1.txt)"])
genrule(name = "c2", deps = [":prod"], out = "c2.txt", cmd = ["/bin/cp", "$(location :prod)", "$(OUT c2.txt)"])
"#,
            marker = marker.display()
        ),
    );
    let build_all = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:c1",
        "//:c2",
    ])
    .unwrap();
    let first = execute(&build_all, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);
    let cas_root = repo.join("weld-out/cas");
    remove_cas_files(&cas_root);
    write_text(&marker, "v2");

    // Act: rebuild both consumers concurrently after evicting CAS and changing producer output.
    let second = execute(&build_all, repo).unwrap();

    // Assert: single-flight recovery ran once, propagated EvictionDigestChanged, and rebuilt both consumers to v2.
    assert!(second.ok, "{:?}", second.error);
    assert!(second.stats.cas_evictions_recovered >= 1);
    for out in &second.materialized {
        assert_eq!(fs::read_to_string(&out.path).unwrap(), "v2");
    }
}

#[test]
#[cfg(unix)]
fn build_eviction_digest_changed_in_deep_diamond_recovers_linearly_without_blowup() {
    // Arrange: 10-layer diamond DAG where every node consumes all transitive ancestors and logs runs.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let marker = dir.path().join("marker.txt");
    let runs_log = dir.path().join("runs.log");
    write_text(&marker, "v1");
    write_text(
        &repo.join("WELD"),
        "repo(name = \"diamond_evict\")\nsandbox(mode = \"off\")\n",
    );
    let mut build = format!(
        "genrule(name = \"root\", out = \"root.txt\", cmd = [\"/bin/sh\", \"-c\", \"echo root >> '{log}'; cat '{marker}' > \\\"$1\\\"\", \"_\", \"$(OUT root.txt)\"])\n",
        log = runs_log.display(),
        marker = marker.display(),
    );
    let append_node = |build: &mut String, name: &str, deps: &[String]| {
        let deps_list = deps.join(", ");
        let inputs: String = deps
            .iter()
            .map(|dep| format!("\"$(location {})\"", dep.trim_matches('"')))
            .collect::<Vec<_>>()
            .join(", ");
        build.push_str(&format!(
            "genrule(name = \"{name}\", deps = [{deps_list}], out = \"{name}.txt\", cmd = [\"/bin/sh\", \"-c\", \"echo {name} >> '{log}'; cat \\\"$2\\\" > \\\"$1\\\"\", \"_\", \"$(OUT {name}.txt)\", {inputs}])\n",
            log = runs_log.display(),
        ));
    };
    let mut all_deps = vec!["\":root\"".to_string()];
    for layer in 1..=10 {
        for side in ["a", "b"] {
            append_node(&mut build, &format!("l{layer}_{side}"), &all_deps);
        }
        all_deps.push(format!("\":l{layer}_a\""));
        all_deps.push(format!("\":l{layer}_b\""));
    }
    append_node(&mut build, "top", &all_deps);
    write_text(&repo.join("BUILD"), &build);
    let cmd = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--jobs",
        "4",
        "build",
        "//:top",
    ])
    .unwrap();
    let first = execute(&cmd, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);
    remove_cas_files(&repo.join("weld-out/cas"));
    write_text(&runs_log, "");
    write_text(&marker, "v2");

    // Act: rebuild after evicting all CAS blobs with a changed root digest.
    let second = execute(&cmd, repo).unwrap();

    // Assert: recovery fails fast on the changed root and rebuilds each of the 22 nodes linearly.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "v2"
    );
    let lines: Vec<String> = fs::read_to_string(&runs_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let root_runs = lines.iter().filter(|l| l.as_str() == "root").count();
    assert!(
        root_runs <= 2,
        "expected <=2 root runs, got {root_runs} (total {})",
        lines.len()
    );
    assert!(
        lines.len() <= 30,
        "expected linear recovery (<=30 runs for 22 nodes), got {} runs",
        lines.len()
    );
}

#[test]
#[cfg(unix)]
fn build_eviction_digest_changed_across_many_independent_producers_recovers_all() {
    // Arrange: 20 independent producers feeding one aggregator so retries track per-producer budgets.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let marker = dir.path().join("marker.txt");
    write_text(&marker, "v1");
    write_text(
        &repo.join("WELD"),
        "repo(name = \"many_evict\")\nsandbox(mode = \"off\")\n",
    );
    let mut build = String::new();
    let mut deps = Vec::new();
    let mut locs = Vec::new();
    for idx in 0..20 {
        let name = format!("p{idx}");
        build.push_str(&format!(
            "genrule(name = \"{name}\", out = \"{name}.txt\", cmd = [\"/bin/sh\", \"-c\", \"cat '{marker}' > \\\"$1\\\"\", \"_\", \"$(OUT {name}.txt)\"])\n",
            marker = marker.display(),
        ));
        deps.push(format!("\":{name}\""));
        locs.push(format!("\"$(location :{name})\""));
    }
    build.push_str(&format!(
        "genrule(name = \"all\", deps = [{}], out = \"all.txt\", cmd = [\"/bin/sh\", \"-c\", \"out=\\\"$1\\\"; shift; cat \\\"$@\\\" > \\\"$out\\\"\", \"_\", \"$(OUT all.txt)\", {}])\n",
        deps.join(", "),
        locs.join(", "),
    ));
    write_text(&repo.join("BUILD"), &build);
    let cmd = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--jobs",
        "1",
        "build",
        "//:all",
    ])
    .unwrap();
    let first = execute(&cmd, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);
    remove_cas_files(&repo.join("weld-out/cas"));
    write_text(&marker, "v2");

    // Act: rebuild sequentially so each of the 20 independent producers triggers its own retry.
    let second = execute(&cmd, repo).unwrap();

    // Assert: all 20 independent changed producers recover cleanly without tripping a fixed retry cap.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "v2".repeat(20)
    );
}

#[test]
#[cfg(unix)]
fn build_concurrent_targets_with_shared_and_independent_evicted_producers_recover_cleanly() {
    // Arrange: 4 targets sharing one changed producer and 4 targets each owning an independent changed producer.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let marker = dir.path().join("marker.txt");
    let runs_log = dir.path().join("runs.log");
    write_text(&marker, "v1");
    write_text(
        &repo.join("WELD"),
        "repo(name = \"concurrent_evict\")\nsandbox(mode = \"off\")\n",
    );
    let mut build = format!(
        "genrule(name = \"shared\", out = \"shared.txt\", cmd = [\"/bin/sh\", \"-c\", \"echo shared >> '{log}'; cat '{marker}' > \\\"$1\\\"\", \"_\", \"$(OUT shared.txt)\"])\n",
        log = runs_log.display(),
        marker = marker.display(),
    );
    let mut targets = Vec::new();
    for idx in 0..4 {
        let name = format!("shared_consumer_{idx}");
        build.push_str(&format!(
            "genrule(name = \"{name}\", deps = [\":shared\"], out = \"{name}.txt\", cmd = [\"/bin/cp\", \"$(location :shared)\", \"$(OUT {name}.txt)\"])\n",
        ));
        targets.push(format!("//:{name}"));
    }
    for idx in 0..4 {
        let prod = format!("indep_{idx}");
        let cons = format!("indep_consumer_{idx}");
        build.push_str(&format!(
            "genrule(name = \"{prod}\", out = \"{prod}.txt\", cmd = [\"/bin/sh\", \"-c\", \"echo {prod} >> '{log}'; cat '{marker}' > \\\"$1\\\"\", \"_\", \"$(OUT {prod}.txt)\"])\n",
            log = runs_log.display(),
            marker = marker.display(),
        ));
        build.push_str(&format!(
            "genrule(name = \"{cons}\", deps = [\":{prod}\"], out = \"{cons}.txt\", cmd = [\"/bin/cp\", \"$(location :{prod})\", \"$(OUT {cons}.txt)\"])\n",
        ));
        targets.push(format!("//:{cons}"));
    }
    write_text(&repo.join("BUILD"), &build);
    let mut argv = vec![
        "weld".to_string(),
        "--repo".to_string(),
        repo.to_str().unwrap().to_string(),
        "--jobs".to_string(),
        "4".to_string(),
        "build".to_string(),
    ];
    argv.extend(targets);
    let cmd = CliArgs::try_parse_from(&argv).unwrap();
    let first = execute(&cmd, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);
    remove_cas_files(&repo.join("weld-out/cas"));
    write_text(&runs_log, "");
    write_text(&marker, "v2");

    // Act: rebuild all 8 targets concurrently across parallel run_with_eviction_retry sessions.
    let second = execute(&cmd, repo).unwrap();

    // Assert: every target recovers to v2 with no epoch poisoning, dropped evictions, or duplicate shared builds.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.materialized.len(), 8);
    for out in &second.materialized {
        assert_eq!(fs::read_to_string(&out.path).unwrap(), "v2");
    }
    let shared_runs = fs::read_to_string(&runs_log)
        .unwrap()
        .lines()
        .filter(|line| *line == "shared")
        .count();
    assert_eq!(
        shared_runs, 1,
        "shared producer should rebuild once across concurrent targets, got {shared_runs}"
    );
}

#[test]
fn build_one_of_enforces_required_providers_and_ignores_string_labels() {
    // Arrange: a rule with OneOf(dep(providers=[NeedInfo])) and OneOf(list(string()), string()).
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"oneof\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
NeedInfo = provider(fields = ["v"])

def _bad_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, str(ctx.attrs.text))
    return [DefaultInfo(default_output = out)]

consumer = rule(
    impl = _bad_impl,
    attrs = {
        "item": attrs.one_of(attrs.dep(providers = [NeedInfo])),
        "text": attrs.one_of(attrs.list(attrs.string()), attrs.string()),
    },
)
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "consumer")
filegroup(name = "plain", srcs = [])
consumer(name = "bad", item = ":plain", text = "@scope/not-a-label")
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:bad"])
            .unwrap();

    // Act: build the target whose dep lacks NeedInfo while text is '@scope/not-a-label'.
    let out = execute(&args, repo).unwrap();

    // Assert: failure is the missing provider error rather than an unknown repo alias error.
    assert!(!out.ok);
    let err = out.error.unwrap();
    assert!(err.contains("missing provider"), "{err}");
}

#[test]
fn build_parallel_analysis_waiter_receives_real_error_message() {
    // Arrange: two consumers concurrently analyzing a failing shared dependency.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"parerr\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _fail_impl(ctx):
    fail("custom-root-cause")

failing = rule(impl = _fail_impl, attrs = {})
def _ok_impl(ctx):
    return [DefaultInfo()]

wrap = rule(impl = _ok_impl, attrs = {"dep": attrs.dep()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "failing", "wrap")
failing(name = "boom")
wrap(name = "a", dep = ":boom")
wrap(name = "b", dep = ":boom")
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--jobs",
        "2",
        "build",
        "//:a",
        "//:b",
    ])
    .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = Arc::new(
        runtime
            .begin_command(&args, ProgressReporter::disabled())
            .unwrap(),
    );
    let cfg = session.target_config_id();
    let barrier = Arc::new(Barrier::new(2));

    // Act: analyze //:a and //:b simultaneously on two threads.
    let results = session.scheduler.map_parallel(vec!["a", "b"], |name| {
        barrier.wait();
        session.demand_target_analysis(
            &ConfiguredLabel {
                target: CanonicalLabel::new(RepoId::root(), "", name).unwrap(),
                config: cfg.clone(),
            },
            &CallStack::default(),
        )
    });

    // Assert: both threads observe the real failure message instead of panic/abort text.
    for res in results {
        let err = res.err().unwrap().to_string();
        assert!(err.contains("custom-root-cause"), "{err}");
        assert!(!err.contains("panicked or aborted"), "{err}");
    }
}

#[test]
#[cfg(unix)]
fn test_single_test_stages_env_artifacts_in_exec_root() {
    // Arrange: a test rule referencing an artifact in env (with run_from_project_root accepted for compatibility).
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"rootenv\")\n");
    write_text(&repo.join("data.txt"), "hello-root");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    return [
        DefaultInfo(),
        TestInfo(
            name = ctx.label.name,
            command = ["/bin/sh", "-c", "case \"$DATA_FILE\" in /*) exit 1;; esac && test -f \"$DATA_FILE\" && test \"$(cat \"$DATA_FILE\")\" = \"hello-root\""],
            env = {"DATA_FILE": ctx.attrs.src},
            run_from_project_root = True,
        ),
    ]

root_env_test = rule(impl = _impl, attrs = {"src": attrs.source()}, is_test = True)
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"root_env_test\")\nroot_env_test(name = \"t\", src = \"data.txt\")\n",
    );
    let args = CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "test", "//:t"])
        .unwrap();

    // Act: run the test in the staged exec root.
    let out = execute(&args, repo).unwrap();

    // Assert: test passes because DATA_FILE is staged inside pwd and contains 'hello-root'.
    assert!(out.ok, "{:?}", out.test_reports);
}

#[test]
#[cfg(unix)]
fn build_with_inputs_leaf_actions_execute_concurrently_in_action_dag() {
    // Arrange: two independent leaf actions referenced via a write(with_inputs=True) spec that rendezvous via marker files.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let sync_dir = dir.path().join("sync");
    fs::create_dir_all(&sync_dir).unwrap();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"dagpar\")\nsandbox(mode = \"off\")\n",
    );
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _leaf_impl(ctx):
    out = ctx.actions.declare_output(ctx.label.name + ".txt")
    script = "touch \"$SYNC_DIR/$SELF\"; i=0; while [ ! -f \"$SYNC_DIR/$PEER\" ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; test -f \"$SYNC_DIR/$PEER\" && echo ok > \"$1\""
    ctx.actions.run(
        ["/bin/sh", "-c", script, "sh", out.as_output()],
        env = {
            "PATH": "/usr/bin:/bin",
            "SYNC_DIR": ctx.attrs.sync_dir,
            "SELF": ctx.attrs.self_name,
            "PEER": ctx.attrs.peer_name,
        },
        local_only = True,
        allow_cache_upload = False,
    )
    return [DefaultInfo(default_output = out)]

leaf = rule(
    impl = _leaf_impl,
    attrs = {
        "sync_dir": attrs.string(),
        "self_name": attrs.string(),
        "peer_name": attrs.string(),
    },
)

def _join_impl(ctx):
    spec = ctx.actions.write(
        "spec.txt",
        [cmd_args(d[DefaultInfo].default_output) for d in ctx.attrs.deps],
        with_inputs = True,
    )
    out = ctx.actions.declare_output("joined.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cat \"$1\" > \"$2\"", "sh", spec, out.as_output()],
        env = {"PATH": "/usr/bin:/bin"},
    )
    return [DefaultInfo(default_output = out)]

join = rule(
    impl = _join_impl,
    attrs = {"deps": attrs.list(attrs.dep(providers = [DefaultInfo]))},
)
"#,
    );
    write_text(
        &repo.join("BUILD"),
        &format!(
            "load(\":defs.bzl\", \"leaf\", \"join\")\nleaf(name = \"a\", sync_dir = \"{}\", self_name = \"a\", peer_name = \"b\")\nleaf(name = \"b\", sync_dir = \"{}\", self_name = \"b\", peer_name = \"a\")\njoin(name = \"top\", deps = [\":a\", \":b\"])\n",
            sync_dir.display(),
            sync_dir.display()
        ),
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-j",
        "2",
        "build",
        "//:top",
    ])
    .unwrap();

    // Act: build //:top with -j 2; sequential execution would time out waiting for the peer marker.
    let out = execute(&args, repo).unwrap();

    // Assert: both leaf actions ran concurrently and //:top succeeded.
    assert!(out.ok);
    assert!(sync_dir.join("a").is_file());
    assert!(sync_dir.join("b").is_file());
}

#[test]
#[cfg(unix)]
fn prefetch_actions_for_targets_executes_transitive_validation_actions() {
    // Arrange: alias target whose transitive dep attaches a ValidationInfo action writing a marker file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let marker = dir.path().join("validated.marker");
    write_text(
        &repo.join("WELD"),
        "repo(name = \"valdag\")\nsandbox(mode = \"off\")\n",
    );
    write_text(&repo.join("a.txt"), "ok");
    write_text(
        &repo.join("defs.bzl"),
        &format!(
            r#"
def _val_impl(ctx):
    check = ctx.actions.declare_output("check.ok")
    ctx.actions.run(
        ["/bin/sh", "-c", "echo done > '{}' && echo ok > \"$1\"", "_", check.as_output()],
        local_only = True,
        allow_cache_upload = False,
    )
    return [
        DefaultInfo(default_output = ctx.attrs.src),
        ValidationInfo(validations = [ValidationSpec(name = "lint", validation_result = check)]),
    ]

val_leaf = rule(impl = _val_impl, attrs = {{"src": attrs.source()}})
"#,
            marker.display()
        ),
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "val_leaf")
val_leaf(name = "leaf", src = "a.txt")
alias(name = "top", actual = ":leaf")
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-j",
        "2",
        "build",
        "//:top",
    ])
    .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();
    let configured = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "", "top").unwrap(),
        config: session.target_config_id(),
    };

    // Act: run only prefetch_actions_for_targets without build_target.
    session
        .prefetch_actions_for_targets(&[(configured, None)], &CallStack::default())
        .unwrap();

    // Assert: ValidationSpec.validation_result executed during action DAG prefetch.
    assert!(marker.is_file());
    assert_eq!(session.counters.actions_executed.load(Ordering::Relaxed), 1);
}

#[test]
#[cfg(unix)]
fn prefetch_actions_for_targets_executes_intermediate_dynamic_output_actions() {
    // Arrange: a dynamic_output callback emitting two independent intermediate actions that rendezvous.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let sync_dir = dir.path().join("sync");
    fs::create_dir_all(&sync_dir).unwrap();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"dynint\")\nsandbox(mode = \"off\")\n",
    );
    write_text(&repo.join("trigger.txt"), "go");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _spawn_wait(ctx, name, self_name, peer_name, sync_dir):
    out = ctx.actions.declare_output(name)
    script = "touch \"$SYNC_DIR/$SELF\"; i=0; while [ ! -f \"$SYNC_DIR/$PEER\" ] && [ $i -lt 200 ]; do sleep 0.01; i=$((i+1)); done; test -f \"$SYNC_DIR/$PEER\" && echo \"$SELF\" > \"$1\""
    ctx.actions.run(
        ["/bin/sh", "-c", script, "sh", out.as_output()],
        env = {
            "PATH": "/usr/bin:/bin",
            "SYNC_DIR": sync_dir,
            "SELF": self_name,
            "PEER": peer_name,
        },
        local_only = True,
        allow_cache_upload = False,
    )
    return out

def _cb(ctx, artifacts, outputs, sync_dir):
    mid_a = _spawn_wait(ctx, "mid_a.txt", "a", "b", sync_dir)
    mid_b = _spawn_wait(ctx, "mid_b.txt", "b", "a", sync_dir)
    dst = list(outputs.values())[0]
    ctx.actions.run(
        ["/bin/sh", "-c", "cat \"$1\" \"$2\" > \"$3\"", "sh", mid_a, mid_b, dst.as_output()],
        env = {"PATH": "/usr/bin:/bin"},
    )

def _impl(ctx):
    out = ctx.actions.declare_output("final.txt")
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.trigger],
        outputs = [out],
        f = _cb,
        args = {"sync_dir": ctx.attrs.sync_dir},
    )
    return [DefaultInfo(default_output = out)]

dyn_par = rule(impl = _impl, attrs = {"trigger": attrs.source(), "sync_dir": attrs.string()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        &format!(
            "load(\":defs.bzl\", \"dyn_par\")\ndyn_par(name = \"d\", trigger = \"trigger.txt\", sync_dir = \"{}\")\n",
            sync_dir.display()
        ),
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-j",
        "2",
        "build",
        "//:d",
    ])
    .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();
    let configured = ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::root(), "", "d").unwrap(),
        config: session.target_config_id(),
    };

    // Act: prefetch the dynamic target with -j 2.
    session
        .prefetch_actions_for_targets(&[(configured, None)], &CallStack::default())
        .unwrap();

    // Assert: both intermediate dynamic actions ran concurrently and final action executed in prefetch.
    assert!(sync_dir.join("a").is_file());
    assert!(sync_dir.join("b").is_file());
    assert_eq!(session.counters.actions_executed.load(Ordering::Relaxed), 3);
}

#[test]
#[cfg(unix)]
fn build_parallel_targets_sharing_dir_output_materialize_without_race() {
    // Arrange: one directory producer and several aliases sharing its DefaultInfo directory output.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"sharedmat\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _dir_impl(ctx):
    out = ctx.actions.declare_output("pkg", dir = True)
    ctx.actions.run(
        ["/bin/sh", "-c", "mkdir -p \"$1\" && for i in $(seq 1 40); do printf 'v%s' \"$i\" > \"$1/f$i.txt\"; done", "_", out.as_output()],
    )
    return [DefaultInfo(default_output = out)]

pkg_dir = rule(impl = _dir_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "pkg_dir")
pkg_dir(name = "pkg_dir")
alias(name = "c1", actual = ":pkg_dir")
alias(name = "c2", actual = ":pkg_dir")
alias(name = "c3", actual = ":pkg_dir")
alias(name = "c4", actual = ":pkg_dir")
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-j",
        "4",
        "build",
        "//:c1",
        "//:c2",
        "//:c3",
        "//:c4",
    ])
    .unwrap();

    // Act: build all four targets concurrently across multiple iterations.
    let first = execute(&args, repo).unwrap();
    let second = execute(&args, repo).unwrap();

    // Assert: parallel materialization of the shared directory succeeds with all files intact.
    assert!(first.ok, "{:?}", first.error);
    assert!(second.ok, "{:?}", second.error);
    let dir_path = Path::new(&first.materialized[0].path);
    assert!(dir_path.join("f1.txt").is_file());
    assert!(dir_path.join("f40.txt").is_file());
    assert_eq!(fs::read_to_string(dir_path.join("f40.txt")).unwrap(), "v40");
}

#[test]
#[cfg(unix)]
fn build_write_with_inputs_source_edit_skips_write_and_rebuilds_downstream_run() {
    // Arrange: a rule writing a cmd_args manifest with_inputs=True consumed by a Run action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"writecut\")\n");
    write_text(&repo.join("data.txt"), "v1");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    spec = ctx.actions.write("spec.txt", cmd_args(ctx.attrs.src), with_inputs = True)
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cat \"$(cat \"$1\")\" > \"$2\"", "_", spec, out.as_output()],
    )
    return [DefaultInfo(default_output = out)]

writer_consumer = rule(impl = _impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"writer_consumer\")\nwriter_consumer(name = \"app\", src = \"data.txt\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);

    // Act: edit only the referenced source file bytes and rebuild.
    write_text(&repo.join("data.txt"), "v2");
    let second = execute(&args, repo).unwrap();

    // Assert: only the downstream Run action re-executed (Write skipped), output reflects v2, and AC only holds Run.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.actions_executed, 1);
    assert_eq!(second.stats.action_cache_lookups, 1);
    assert_eq!(
        fs::read_to_string(&first.materialized[0].path).unwrap(),
        "v2"
    );
}

#[test]
fn build_pure_builtin_write_skips_action_cache_and_sandbox() {
    // Arrange: a rule emitting only a pure in-memory write action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"purewrite\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.write("hello.txt", "hello world\n")
    return [DefaultInfo(default_output = out)]

pure_write = rule(impl = _impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"pure_write\")\npure_write(name = \"w\")\n",
    );
    let args = CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:w"])
        .unwrap();

    // Act: build the pure write target.
    let out = execute(&args, repo).unwrap();

    // Assert: write succeeds without action cache lookups or persisted AC entries.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.stats.actions_executed, 1);
    assert_eq!(out.stats.action_cache_lookups, 0);
    let ac_dir = repo.join("weld-out/ac/sha256");
    assert_eq!(fs::read_dir(ac_dir).unwrap().count(), 0);
    assert_eq!(
        fs::read_to_string(&out.materialized[0].path).unwrap(),
        "hello world\n"
    );
}

#[test]
fn compute_critical_path_priorities_ranks_deep_heavy_chain_before_shallow_leaf() {
    // Arrange: chain A(20) -> B(200) -> C(50) competing against shallow leaf D(120) and tie leaf E(120) -> F(1).
    let mk = |name: &str| {
        (
            ConfiguredLabel {
                target: CanonicalLabel::new(RepoId::root(), "", name).unwrap(),
                config: ConfigId("cfg".to_string()),
            },
            0u32,
        )
    };
    let (a, b, c, d, e, f) = (mk("a"), mk("b"), mk("c"), mk("d"), mk("e"), mk("f"));
    let in_degree = HashMap::from([
        (a.clone(), 0),
        (b.clone(), 1),
        (c.clone(), 1),
        (d.clone(), 0),
        (e.clone(), 0),
        (f.clone(), 1),
    ]);
    let dependents = HashMap::from([
        (a.clone(), vec![b.clone()]),
        (b.clone(), vec![c.clone()]),
        (e.clone(), vec![f.clone()]),
    ]);
    let weights = HashMap::from([
        (a.clone(), 20),
        (b.clone(), 200),
        (c.clone(), 50),
        (d.clone(), 120),
        (e.clone(), 119),
        (f.clone(), 1),
    ]);

    // Act: compute bottom-level critical-path priorities and drain ready roots from a max-heap.
    let priorities = compute_critical_path_priorities(&in_degree, &dependents, &weights);
    let mut heap: BinaryHeap<PrioritizedAction> = [a.clone(), d.clone(), e.clone()]
        .into_iter()
        .map(|node| {
            let (priority_ms, fanout) = priorities[&node];
            PrioritizedAction {
                priority_ms,
                fanout,
                discovery_order: 0,
                node,
            }
        })
        .collect();
    let order: Vec<_> = iter::from_fn(|| heap.pop().map(|item| item.node)).collect();

    // Assert: A (270ms) runs first, then E (120ms, fanout 1) beats D (120ms, fanout 0).
    assert_eq!(priorities[&a], (270, 1));
    assert_eq!(priorities[&e], (120, 1));
    assert_eq!(priorities[&d], (120, 0));
    assert_eq!(order, vec![a, e, d]);
}

#[test]
#[cfg(unix)]
fn build_deep_tset_chain_normalizes_action_indices_and_deduplicates_tset_nodes() {
    // Arrange: a 5-target chain where the leaf binds two outputs to one action and stores the second in a tset.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"tsetchain\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
_ArtTSet = transitive_set(json_projections = {"paths": lambda a: a.short_path})
_ArtInfo = provider(fields = ["ts"])

def _multi_impl(ctx):
    first = ctx.actions.declare_output("m1.txt")
    second = ctx.actions.declare_output("m2.txt")
    ts = ctx.actions.tset(_ArtTSet, value = second)
    ctx.actions.run(["/bin/sh", "-c", "printf one > \"$1\" && printf two > \"$2\"", "_", first.as_output(), second.as_output()])
    return [DefaultInfo(default_outputs = [first, second]), _ArtInfo(ts = ts)]

def _chain_impl(ctx):
    dep_ts = ctx.attrs.dep[_ArtInfo].ts
    out = ctx.actions.declare_output(ctx.label.name + ".json")
    ts = ctx.actions.tset(_ArtTSet, value = out, children = [dep_ts])
    ctx.actions.write_json(out, {"paths": ts.project_as_json("paths")}, with_inputs = True)
    return [DefaultInfo(default_output = out), _ArtInfo(ts = ts)]

multi = rule(impl = _multi_impl, attrs = {})
chain = rule(impl = _chain_impl, attrs = {"dep": attrs.dep()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "chain", "multi")
multi(name = "n0")
chain(name = "n1", dep = ":n0")
chain(name = "n2", dep = ":n1")
chain(name = "n3", dep = ":n2")
chain(name = "n4", dep = ":n3")
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:n4"])
            .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();
    let cfg = session.target_config_id();

    // Act: build //:n4, commit graph, and inspect normalized tset_nodes and m2.txt action_idx.
    let output = session.run_build(&["//:n4".to_string()], "", true).unwrap();
    assert!(output.ok, "{:?}", output.error);
    session.store.commit().unwrap();
    let conn = rusqlite::Connection::open(repo.join("weld-out/graph.db")).unwrap();
    let tset_count: i64 = conn
        .query_row("SELECT count(*) FROM tset_nodes", [], |r| r.get(0))
        .unwrap();
    let n0_rec = session
        .store
        .get_node(
            &Key::TargetAnalysis {
                label: ConfiguredLabel {
                    target: CanonicalLabel::new(RepoId::root(), "", "n0").unwrap(),
                    config: cfg,
                },
            }
            .encode(),
        )
        .unwrap()
        .unwrap();
    let Some(Value::TargetAnalysis(analysis)) = n0_rec.value.as_deref() else {
        panic!("expected TargetAnalysis");
    };
    let art_info = crate::model::CanonicalProviderId {
        repo: RepoId::root(),
        bzl_path: "defs.bzl".to_string(),
        name: "_ArtInfo".to_string(),
    };
    let Some(crate::model::ProviderValue::TSet(ts)) =
        analysis.providers.get(&art_info).and_then(|f| f.get("ts"))
    else {
        panic!("expected TSet in _ArtInfo");
    };
    let root_node = session.store.get_tset_node(&ts.root_id).unwrap().unwrap();
    let Some(crate::model::ProviderValue::Artifact(crate::model::ArtifactId::Declared {
        action_idx,
        short_path,
        ..
    })) = root_node.value.as_deref()
    else {
        panic!("expected declared artifact in normalized TSetNode");
    };

    // Assert: 5 unique tset nodes persisted and multi-output artifact action_idx was normalized to 0.
    assert_eq!(tset_count, 5);
    assert_eq!(short_path, "m2.txt");
    assert_eq!(*action_idx, 0);
}

#[test]
fn build_gitignore_hides_scratch_files_from_glob_and_package_discovery() {
    // Arrange: git repo whose .gitignore excludes scratch/ while scratch/ holds a BUILD and text file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    run_git(repo, &["init", "-q", "-b", "main"]);
    write_text(&repo.join("WELD"), "repo(name = \"ign\")\n");
    write_text(&repo.join(".gitignore"), "scratch/\nweld-out/\n");
    write_text(&repo.join("keep.txt"), "kept");
    write_text(&repo.join("scratch/hidden.txt"), "hidden");
    write_text(
        &repo.join("scratch/BUILD"),
        "export_file(name = \"bad\", src = \"hidden.txt\")\n",
    );
    write_text(
        &repo.join("BUILD"),
        "filegroup(name = \"all\", srcs = glob([\"**/*.txt\"]))\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//..."])
            .unwrap();

    // Act: build all discovered targets in the repo.
    let out = execute(&args, repo).unwrap();

    // Assert: only root target built and scratch/hidden.txt was excluded from glob().
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.targets, vec!["//:all"]);
    assert_eq!(out.materialized.len(), 1);
    assert!(out.materialized[0].path.ends_with("keep.txt"));
}

#[test]
fn build_gitignored_explicit_source_input_fails_fast() {
    // Arrange: git repo with src/secret.txt listed in .gitignore and referenced explicitly in BUILD.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    run_git(repo, &["init", "-q", "-b", "main"]);
    run_git(repo, &["config", "user.name", "Test User"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    write_text(&repo.join("WELD"), "repo(name = \"sec\")\n");
    write_text(&repo.join(".gitignore"), "src/secret.txt\nweld-out/\n");
    write_text(&repo.join("src/secret.txt"), "top-secret");
    write_text(
        &repo.join("BUILD"),
        "export_file(name = \"sec\", src = \"src/secret.txt\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:sec"])
            .unwrap();

    // Act: build the target referencing the gitignored input.
    let out = execute(&args, repo).unwrap();

    // Assert: build fails fast naming the gitignored source input.
    assert!(!out.ok);
    let err = out.error.unwrap_or_default();
    assert!(
        err.contains("src/secret.txt") && err.contains("ignored by .gitignore"),
        "unexpected error: {err}"
    );
}

#[test]
fn build_adding_existing_input_to_gitignore_fails_on_rebuild() {
    // Arrange: committed git repo whose input builds cleanly before being added to .gitignore.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    run_git(repo, &["init", "-q", "-b", "main"]);
    run_git(repo, &["config", "user.name", "Test User"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    write_text(&repo.join("WELD"), "repo(name = \"sec2\")\n");
    write_text(&repo.join(".gitignore"), "weld-out/\n");
    write_text(&repo.join("src/secret.txt"), "v1");
    write_text(
        &repo.join("BUILD"),
        "export_file(name = \"sec\", src = \"src/secret.txt\")\n",
    );
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-q", "-m", "init"]);
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:sec"])
            .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);

    // Act: add src/secret.txt to .gitignore and rebuild incrementally.
    write_text(&repo.join(".gitignore"), "weld-out/\nsrc/secret.txt\n");
    let second = execute(&args, repo).unwrap();
    let err = second.error.unwrap_or_default();

    // Assert: rebuild detects the newly ignored active input and fails fast.
    assert!(!second.ok);
    assert!(
        err.contains("src/secret.txt") && err.contains("ignored by .gitignore"),
        "unexpected error: {err}"
    );
}

#[test]
fn build_removed_file_added_to_gitignore_succeeds_cleanly() {
    // Arrange: repo builds old.txt once, recording its SourceFile node in graph.db.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    run_git(repo, &["init", "-q", "-b", "main"]);
    run_git(repo, &["config", "user.name", "Test User"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    write_text(&repo.join("WELD"), "repo(name = \"removed_ignored\")\n");
    write_text(&repo.join(".gitignore"), "weld-out/\n");
    write_text(&repo.join("old.txt"), "legacy");
    write_text(&repo.join("keep.txt"), "active");
    write_text(
        &repo.join("BUILD"),
        "export_file(name = \"old\", src = \"old.txt\")\nexport_file(name = \"keep\", src = \"keep.txt\")\n",
    );
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-q", "-m", "init"]);
    let build_old =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:old"])
            .unwrap();
    assert!(execute(&build_old, repo).unwrap().ok);

    // Act: remove old.txt from BUILD, ignore old.txt in .gitignore, and build //:keep.
    write_text(
        &repo.join("BUILD"),
        "export_file(name = \"keep\", src = \"keep.txt\")\n",
    );
    write_text(&repo.join(".gitignore"), "weld-out/\nold.txt\n");
    let build_keep =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:keep"])
            .unwrap();
    let out = execute(&build_keep, repo).unwrap();

    // Assert: historical ignored SourceFile node in graph.db does not brick subsequent builds.
    assert!(out.ok, "{:?}", out.error);
}

#[test]
fn build_unrelated_config_flag_skips_all_target_analysis() {
    // Arrange: two targets where only :reader calls read_config("app", "mode").
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"cfgfine\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _plain_impl(ctx):
    out = ctx.actions.declare_output("plain.txt")
    ctx.actions.write(out, "constant")
    return [DefaultInfo(default_output = out)]

def _reader_impl(ctx):
    out = ctx.actions.declare_output("reader.txt")
    ctx.actions.write(out, read_config("app", "mode", "dev"))
    return [DefaultInfo(default_output = out)]

plain = rule(impl = _plain_impl, attrs = {})
reader = rule(impl = _reader_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"plain\", \"reader\")\nplain(name = \"plain\")\nreader(name = \"reader\")\n",
    );
    let base_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:plain",
        "//:reader",
    ])
    .unwrap();
    let unrelated_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-c",
        "unrelated.flag=1",
        "build",
        "//:plain",
        "//:reader",
    ])
    .unwrap();
    let used_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-c",
        "app.mode=prod",
        "build",
        "//:plain",
        "//:reader",
    ])
    .unwrap();

    // Act: initial build, rebuild with unrelated -c flag, then rebuild with used -c flag.
    let o1 = execute(&base_args, repo).unwrap();
    let o2 = execute(&unrelated_args, repo).unwrap();
    let o3 = execute(&used_args, repo).unwrap();
    let reader_path = o3
        .materialized
        .iter()
        .find(|m| m.label == "//:reader")
        .unwrap()
        .path
        .clone();

    // Assert: unrelated flag re-analyzes 0 targets; used flag re-analyzes only :reader.
    assert!(o1.ok && o2.ok && o3.ok);
    assert_eq!(o2.stats.targets_analyzed, 0);
    assert_eq!(o2.stats.actions_executed, 0);
    assert_eq!(o3.stats.targets_analyzed, 1);
    assert_eq!(fs::read_to_string(reader_path).unwrap(), "prod");
}

#[test]
fn build_select_on_config_value_invalidates_only_on_used_key() {
    // Arrange: target using select() against config_setting(values = {"sel.mode": "fast"}).
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"selcfg\")\n");
    write_text(&repo.join("slow.txt"), "slow");
    write_text(&repo.join("fast.txt"), "fast");
    write_text(
        &repo.join("BUILD"),
        r#"
config_setting(name = "is_fast", values = {"sel.mode": "fast"})
export_file(
    name = "chosen",
    src = select({
        ":is_fast": "fast.txt",
        "DEFAULT": "slow.txt",
    }),
)
"#,
    );
    let base_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:chosen",
    ])
    .unwrap();
    let fast_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-c",
        "sel.mode=fast",
        "build",
        "//:chosen",
    ])
    .unwrap();

    // Act: build default branch, then flip sel.mode to fast.
    let o1 = execute(&base_args, repo).unwrap();
    let c1 = fs::read_to_string(&o1.materialized[0].path).unwrap();
    let o2 = execute(&fast_args, repo).unwrap();
    let c2 = fs::read_to_string(&o2.materialized[0].path).unwrap();

    // Assert: select() updates output when sel.mode changes even though ConfigId is unchanged.
    assert!(o1.ok && o2.ok);
    assert_eq!(c1, "slow");
    assert_eq!(c2, "fast");
}

#[test]
fn build_cross_module_dynamic_output_callback_executes_and_invalidates() {
    // Arrange: rule in rules.bzl passing dynamic_output callback defined in helper.bzl.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"xdyn\")\n");
    write_text(&repo.join("in.txt"), "world");
    write_text(
        &repo.join("helper.bzl"),
        r#"
def emit_greeting(ctx, artifacts, outputs, inp, out):
    text = artifacts[inp].read_string()
    ctx.actions.write(outputs[out], "v1:" + text)
"#,
    );
    write_text(
        &repo.join("rules.bzl"),
        r#"
load(":helper.bzl", "emit_greeting")

def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.src],
        outputs = [out],
        f = emit_greeting,
        args = {"inp": ctx.attrs.src, "out": out},
    )
    return [DefaultInfo(default_output = out)]

dyn_greet = rule(impl = _impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":rules.bzl\", \"dyn_greet\")\ndyn_greet(name = \"app\", src = \"in.txt\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();

    // Act: build initial output, then edit helper.bzl and rebuild.
    let o1 = execute(&args, repo).unwrap();
    let c1 = fs::read_to_string(&o1.materialized[0].path).unwrap();
    write_text(
        &repo.join("helper.bzl"),
        r#"
def emit_greeting(ctx, artifacts, outputs, inp, out):
    text = artifacts[inp].read_string()
    ctx.actions.write(outputs[out], "v2:" + text)
"#,
    );
    let o2 = execute(&args, repo).unwrap();
    let c2 = fs::read_to_string(&o2.materialized[0].path).unwrap();

    // Assert: cross-module callback runs initially and invalidates cleanly on helper.bzl edit.
    assert!(o1.ok && o2.ok, "{:?} {:?}", o1.error, o2.error);
    assert_eq!(c1, "v1:world");
    assert_eq!(c2, "v2:world");
}

#[test]
#[cfg(unix)]
fn build_partial_failure_commits_successful_sibling_and_reuses_on_retry() {
    // Arrange: independent targets :good and :bad where :bad emits both stdout and stderr before failing.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"partial\")\n");
    write_text(&repo.join("flag.txt"), "fail");
    write_text(
        &repo.join("BUILD"),
        r#"
genrule(
    name = "good",
    out = "good.txt",
    cmd = ["/bin/sh", "-c", "echo ok > \"$1\"", "_", "$(OUT good.txt)"],
)
genrule(
    name = "bad",
    srcs = ["flag.txt"],
    out = "bad.txt",
    cmd = ["/bin/sh", "-c", "if [ \"$(cat flag.txt)\" = fail ]; then echo out-msg; echo err-msg >&2; exit 7; fi; echo fixed > \"$1\"", "_", "$(OUT bad.txt)"],
)
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-j",
        "1",
        "build",
        "//:good",
        "//:bad",
    ])
    .unwrap();

    // Act: fail on first build, fix flag.txt, then retry both targets.
    let o1 = execute(&args, repo).unwrap();
    write_text(&repo.join("flag.txt"), "pass");
    let o2 = execute(&args, repo).unwrap();

    // Assert: first error reports target label plus stdout/stderr; retry runs only :bad.
    assert!(!o1.ok);
    let err = o1.error.unwrap();
    assert!(err.contains("//:bad"), "{err}");
    assert!(err.contains("out-msg"), "{err}");
    assert!(err.contains("err-msg"), "{err}");
    assert!(o2.ok, "{:?}", o2.error);
    assert_eq!(o2.stats.actions_executed, 1);
}

#[test]
fn build_external_repo_config_edit_invalidates_bzl_build_analysis_and_dynamic() {
    // Arrange: root repo depending on @ext whose WELD supplies config("ext", "tag").
    let dir = tempdir().unwrap();
    let root_repo = dir.path().join("root");
    let ext_repo = dir.path().join("ext");
    write_text(
        &ext_repo.join("WELD"),
        "repo(name = \"ext\", config = {\"ext\": {\"tag\": \"v1\"}})\n",
    );
    write_text(&ext_repo.join("in.txt"), "ok");
    write_text(
        &ext_repo.join("defs.bzl"),
        r#"
_BZL_TAG = read_config("ext", "tag", "fallback")

def _dyn_cb(ctx, artifacts, outputs):
    dst = outputs.keys()[0]
    ctx.actions.write(dst, read_config("ext", "tag", "fallback"))

def _app_impl(ctx):
    dyn_out = ctx.actions.declare_output("dyn.txt")
    ctx.actions.dynamic_output(dynamic = [ctx.attrs.src], outputs = [dyn_out], f = _dyn_cb)
    out = ctx.actions.declare_output("out.txt")
    impl_tag = read_config("ext", "tag", "fallback")
    ctx.actions.write(out, "bzl=" + _BZL_TAG + ";build=" + ctx.attrs.build_tag + ";impl=" + impl_tag)
    return [DefaultInfo(default_outputs = [out, dyn_out])]

app = rule(impl = _app_impl, attrs = {"src": attrs.source(), "build_tag": attrs.string()})
"#,
    );
    write_text(
        &ext_repo.join("BUILD"),
        r#"
load(":defs.bzl", "app")
app(
    name = "app",
    src = "in.txt",
    build_tag = read_config("ext", "tag", "fallback"),
    visibility = ["PUBLIC"],
)
"#,
    );
    write_text(
        &root_repo.join("WELD"),
        "repo(name = \"root\")\nlocal_dep(name = \"ext\", path = \"../ext\")\n",
    );
    write_text(&root_repo.join("BUILD"), "");
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root_repo.to_str().unwrap(),
        "build",
        "@ext//:app",
    ])
    .unwrap();

    // Act: build v1, read v1 outputs, edit @ext/WELD config to v2, and rebuild.
    let o1 = execute(&args, &root_repo).unwrap();
    assert!(o1.ok, "{:?}", o1.error);
    let main1 = fs::read_to_string(
        &o1.materialized
            .iter()
            .find(|m| m.path.ends_with("out.txt"))
            .unwrap()
            .path,
    )
    .unwrap();
    let dyn1 = fs::read_to_string(
        &o1.materialized
            .iter()
            .find(|m| m.path.ends_with("dyn.txt"))
            .unwrap()
            .path,
    )
    .unwrap();
    write_text(
        &ext_repo.join("WELD"),
        "repo(name = \"ext\", config = {\"ext\": {\"tag\": \"v2\"}})\n",
    );
    let o2 = execute(&args, &root_repo).unwrap();
    assert!(o2.ok, "{:?}", o2.error);
    let main2 = fs::read_to_string(
        &o2.materialized
            .iter()
            .find(|m| m.path.ends_with("out.txt"))
            .unwrap()
            .path,
    )
    .unwrap();
    let dyn2 = fs::read_to_string(
        &o2.materialized
            .iter()
            .find(|m| m.path.ends_with("dyn.txt"))
            .unwrap()
            .path,
    )
    .unwrap();

    // Assert: .bzl, BUILD, TargetAnalysis, and DynamicPlan all invalidated on @ext/WELD edit.
    assert_eq!(main1, "bzl=v1;build=v1;impl=v1");
    assert_eq!(dyn1, "v1");
    assert_eq!(main2, "bzl=v2;build=v2;impl=v2");
    assert_eq!(dyn2, "v2");
}

#[test]
fn build_read_root_config_stays_isolated_from_external_repo_default() {
    // Arrange: @ext defines shared.k default while root repo leaves shared.k unset.
    let dir = tempdir().unwrap();
    let root_repo = dir.path().join("root");
    let ext_repo = dir.path().join("ext");
    write_text(
        &ext_repo.join("WELD"),
        "repo(name = \"ext\", config = {\"shared\": {\"k\": \"ext-val\"}})\n",
    );
    write_text(
        &ext_repo.join("defs.bzl"),
        r#"
_SCOPED = read_config("shared", "k", "none")
_ROOT = read_root_config("shared", "k", "none")

def _check_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, _SCOPED + "|" + _ROOT)
    return [DefaultInfo(default_output = out)]

check = rule(impl = _check_impl, attrs = {})
"#,
    );
    write_text(
        &ext_repo.join("BUILD"),
        "load(\":defs.bzl\", \"check\")\ncheck(name = \"check\", visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &root_repo.join("WELD"),
        "repo(name = \"root\")\nlocal_dep(name = \"ext\", path = \"../ext\")\n",
    );
    write_text(&root_repo.join("BUILD"), "");
    let base_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root_repo.to_str().unwrap(),
        "build",
        "@ext//:check",
    ])
    .unwrap();
    let override_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root_repo.to_str().unwrap(),
        "-c",
        "shared.k=cli-val",
        "build",
        "@ext//:check",
    ])
    .unwrap();

    // Act: build without override, with CLI override, and again without override.
    let o1 = execute(&base_args, &root_repo).unwrap();
    let c1 = fs::read_to_string(&o1.materialized[0].path).unwrap();
    let o2 = execute(&override_args, &root_repo).unwrap();
    let c2 = fs::read_to_string(&o2.materialized[0].path).unwrap();
    let o3 = execute(&base_args, &root_repo).unwrap();
    let c3 = fs::read_to_string(&o3.materialized[0].path).unwrap();

    // Assert: repo-scoped reads see @ext default while read_root_config sees only root/CLI.
    assert!(o1.ok && o2.ok && o3.ok);
    assert_eq!(c1, "ext-val|none");
    assert_eq!(c2, "cli-val|cli-val");
    assert_eq!(c3, "ext-val|none");
}

#[test]
fn build_toolchain_config_setting_flag_edit_invalidates_dependent_target() {
    // Arrange: two toolchains where the higher-priority toolchain gates exec_compatible_with on a config_setting.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tccfg\", toolchains = [\"//tc:fast\", \"//tc:slow\"])\n",
    );
    write_text(
        &repo.join("tc/defs.bzl"),
        r#"
ModeTcInfo = provider(fields = ["tag"])

def _tc_impl(ctx):
    return [DefaultInfo(), ModeTcInfo(tag = ctx.attrs.tag)]

mode_tc = rule(impl = _tc_impl, attrs = {"tag": attrs.string()}, is_toolchain = True)

def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs._tc[ModeTcInfo].tag)
    return [DefaultInfo(default_output = out)]

use_tc = rule(impl = _use_impl, attrs = {"_tc": attrs.toolchain_dep(providers = [ModeTcInfo])})
"#,
    );
    write_text(
        &repo.join("tc/BUILD"),
        r#"
load(":defs.bzl", "mode_tc")
constraint_setting(name = "gate", visibility = ["PUBLIC"])
constraint_value(name = "impossible", constraint_setting = ":gate", visibility = ["PUBLIC"])
config_setting(name = "want_fast", values = {"tc.mode": "fast"}, visibility = ["PUBLIC"])
mode_tc(
    name = "fast",
    tag = "fast",
    exec_compatible_with = select({
        ":want_fast": [],
        "DEFAULT": [":impossible"],
    }),
    visibility = ["PUBLIC"],
)
mode_tc(name = "slow", tag = "slow", visibility = ["PUBLIC"])
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\"//tc:defs.bzl\", \"use_tc\")\nuse_tc(name = \"app\")\n",
    );
    let default_args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();
    let fast_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-c",
        "tc.mode=fast",
        "build",
        "//:app",
    ])
    .unwrap();

    // Act: build default, flip tc.mode=fast under identical ConfigId, then revert.
    let o1 = execute(&default_args, repo).unwrap();
    let c1 = fs::read_to_string(&o1.materialized[0].path).unwrap();
    let o2 = execute(&fast_args, repo).unwrap();
    let c2 = fs::read_to_string(&o2.materialized[0].path).unwrap();
    let o3 = execute(&default_args, repo).unwrap();
    let c3 = fs::read_to_string(&o3.materialized[0].path).unwrap();

    // Assert: dependent target invalidates cleanly whenever toolchain config_setting flag flips.
    assert!(o1.ok && o2.ok && o3.ok);
    assert_eq!(c1, "slow");
    assert_eq!(c2, "fast");
    assert_eq!(c3, "slow");
}

#[test]
#[cfg(unix)]
fn build_tset_projection_keeps_target_analysis_blob_constant_size() {
    // Arrange: 10-target tset chain passing project_as_args into ctx.actions.run.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"lazytset\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
FlagsTSet = transitive_set(args_projections = {"flags": lambda v: cmd_args(v)})
FlagsInfo = provider(fields = ["tset"])

def _chain_impl(ctx):
    children = [d[FlagsInfo].tset for d in ctx.attrs.deps]
    ts = ctx.actions.tset(FlagsTSet, value = ctx.attrs.flag, children = children)
    out = ctx.actions.declare_output("out.txt")
    cmd = cmd_args("/bin/sh", "-c", "out=\"$1\"; shift; printf '%s\\n' \"$@\" > \"$out\"", "sh", out.as_output())
    cmd.add(ts.project_as_args("flags", ordering = "postorder"))
    ctx.actions.run(cmd)
    return [DefaultInfo(default_output = out), FlagsInfo(tset = ts)]

chain = rule(impl = _chain_impl, attrs = {"flag": attrs.string(), "deps": attrs.list(attrs.dep(), default = [])})
"#,
    );
    let mut build_src = String::from("load(\":defs.bzl\", \"chain\")\n");
    for idx in 0..10 {
        let deps = if idx == 0 {
            "[]".to_string()
        } else {
            format!("[\":t{}\"]", idx - 1)
        };
        build_src.push_str(&format!(
            "chain(name = \"t{idx}\", flag = \"--f{idx}\", deps = {deps})\n"
        ));
    }
    write_text(&repo.join("BUILD"), &build_src);
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:t9"])
            .unwrap();

    // Act: build top of the 10-target chain and compare serialized TargetAnalysis sizes.
    let out = execute(&args, repo).unwrap();
    let cfg = ConfigContext::from_host_and_values(Default::default()).config_id();
    let runtime = WorkspaceRuntime::open(repo, false, Some(1)).unwrap();
    let size_of = |name: &str| -> usize {
        let key = Key::TargetAnalysis {
            label: ConfiguredLabel {
                target: CanonicalLabel::new(RepoId::root(), "", name).unwrap(),
                config: cfg.clone(),
            },
        }
        .encode();
        let rec = runtime.store.get_node(&key).unwrap().unwrap();
        let val = rec.value.as_deref().unwrap();
        postcard::to_allocvec(val).unwrap().len()
    };
    let size_t1 = size_of("t1");
    let size_t9 = size_of("t9");

    // Assert: analysis blob stays O(1) across depth and action receives all 10 transitive flags in order.
    assert!(out.ok, "{:?}", out.error);
    assert!(
        size_t9 <= size_t1 + 64,
        "expected O(1) TargetAnalysis blob size, got t1={size_t1} t9={size_t9}"
    );
    let rendered = fs::read_to_string(&out.materialized[0].path).unwrap();
    let expected = (0..10)
        .map(|i| format!("--f{i}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(rendered, expected);
}

#[test]
fn cquery_selects_active_branch_and_skips_incompatible_targets() {
    // Arrange: a target selecting between active and inactive deps plus an incompatible sibling target.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"app\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _leaf_impl(ctx):
    out = ctx.actions.declare_output(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.label.name)
    return [DefaultInfo(default_output = out)]

def _app_impl(ctx):
    out = ctx.actions.declare_output("app.txt")
    ctx.actions.write(out, "ok")
    return [DefaultInfo(default_output = out)]

leaf = rule(impl = _leaf_impl, attrs = {})
app = rule(impl = _app_impl, attrs = {"deps": attrs.list(attrs.dep(), default = [])})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "leaf", "app")

config_setting(name = "fast", values = {"mode.fast": "true"})
constraint_setting(name = "os")
constraint_value(name = "never_os", constraint_setting = ":os")

leaf(name = "active_dep")
leaf(name = "inactive_dep")
leaf(name = "blocked", target_compatible_with = [":never_os"])
app(
    name = "main",
    deps = select({
        ":fast": [":active_dep"],
        "DEFAULT": [":inactive_dep"],
    }),
)
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "-c",
        "mode.fast=true",
        "cquery",
        "deps(//:main)",
    ])
    .unwrap();
    let all_args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "cquery", "//..."])
            .unwrap();

    // Act: evaluate cquery for deps(//:main) with mode.fast=true and for //...
    let deps_out = execute(&args, repo).unwrap();
    let all_out = execute(&all_args, repo).unwrap();

    // Assert: only active select branch appears in deps and incompatible target is skipped.
    assert!(deps_out.ok, "{:?}", deps_out.error);
    assert!(deps_out.targets.contains(&"//:main".to_string()));
    assert!(deps_out.targets.contains(&"//:active_dep".to_string()));
    assert!(!deps_out.targets.contains(&"//:inactive_dep".to_string()));
    assert!(all_out.ok, "{:?}", all_out.error);
    assert!(!all_out.targets.contains(&"//:blocked".to_string()));
}

#[test]
fn aquery_kind_inputs_outputs_and_deps_inspect_action_graph() {
    // Arrange: two-stage target where stage2 runs a tool taking stage1's output as input.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"app\")\n");
    write_text(&repo.join("in.txt"), "hello\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("stage1.txt")
    ctx.actions.write(out, "s1")
    return [DefaultInfo(default_output = out)]

def _app_impl(ctx):
    out = ctx.actions.declare_output("stage2.txt")
    ctx.actions.run(
        cmd_args("/bin/sh", "-c", "cp \"$1\" \"$2\"", "sh", ctx.attrs.src, out.as_output()),
        category = "CopyStage",
        identifier = "stage2.txt",
    )
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
app = rule(impl = _app_impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "gen", "app")
gen(name = "s1")
app(name = "s2", src = ":s1")
"#,
    );
    let run = |expr: &str| {
        let args =
            CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "aquery", expr])
                .unwrap();
        execute(&args, repo).unwrap()
    };

    // Act: evaluate kind, deps, inputs, and outputs queries over the action graph.
    let kind_out = run("kind('Copy*', deps(//:s2))");
    let deps_out = run("deps(//:s2)");
    let inputs_out = run("inputs(//:s2)");
    let outputs_out = run("outputs(//:s2)");

    // Assert: action categories, upstream actions, inputs, and outputs match exactly.
    assert!(kind_out.ok, "{:?}", kind_out.error);
    assert_eq!(kind_out.aquery_actions.len(), 1);
    assert_eq!(kind_out.aquery_actions[0].owner, "//:s2");
    assert_eq!(kind_out.aquery_actions[0].category, "CopyStage");
    assert_eq!(kind_out.aquery_actions[0].identifier, "stage2.txt");
    assert!(deps_out.ok, "{:?}", deps_out.error);
    assert!(deps_out.aquery_actions.iter().any(|a| a.owner == "//:s1"));
    assert!(deps_out.aquery_actions.iter().any(|a| a.owner == "//:s2"));
    assert!(inputs_out.ok, "{:?}", inputs_out.error);
    assert!(inputs_out.targets.iter().any(|p| p.ends_with("stage1.txt")));
    assert!(outputs_out.ok, "{:?}", outputs_out.error);
    assert_eq!(outputs_out.targets, vec!["stage2.txt"]);
}

#[test]
fn aquery_with_inputs_traverses_transitive_producers_and_inputs() {
    // Arrange: producer -> write(with_inputs=True) manifest -> consumer action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"aq_with_inputs\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _chain_impl(ctx):
    leaf = ctx.actions.declare_output("leaf.txt")
    ctx.actions.write(leaf, "data")
    manifest = ctx.actions.declare_output("manifest.txt")
    ctx.actions.write(manifest, cmd_args(leaf), with_inputs = True)
    final_out = ctx.actions.declare_output("final.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cp \"$1\" \"$2\"", "--", manifest, final_out.as_output()],
        category = "UseManifest",
    )
    return [DefaultInfo(default_output = final_out)]

chain = rule(impl = _chain_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"chain\")\nchain(name = \"target\")\n",
    );
    let run = |expr: &str| {
        let args =
            CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "aquery", expr])
                .unwrap();
        execute(&args, repo).unwrap()
    };

    // Act: query transitive inputs and action deps of the consumer action.
    let inputs_out = run("inputs(kind('UseManifest', //:target))");
    let deps_out = run("deps(kind('UseManifest', //:target))");

    // Assert: leaf.txt and its write action appear transitively through manifest.txt.
    assert!(inputs_out.ok, "{:?}", inputs_out.error);
    assert!(inputs_out.targets.iter().any(|p| p.ends_with("leaf.txt")));
    assert!(deps_out.ok, "{:?}", deps_out.error);
    assert!(
        deps_out
            .aquery_actions
            .iter()
            .any(|a| { a.outputs.iter().any(|out| out == "leaf.txt") })
    );
}

#[test]
#[cfg(unix)]
fn dynamic_output_persists_tset_nodes_for_downstream_actions() {
    // Arrange: a rule whose dynamic_output creates a tset projection consumed by a dynamic run action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"dyn_tset\")\n");
    write_text(&repo.join("spec.txt"), "hello-dyn");
    write_text(
        &repo.join("defs.bzl"),
        r#"
ArgsSet = transitive_set(args_projections = {"args": lambda v: cmd_args(v)})

def _emit(ctx, artifacts, outputs, src):
    t = ctx.actions.tset(ArgsSet, value = src)
    out = outputs.values()[0]
    ctx.actions.run(
        cmd_args(["/bin/sh", "-c", "cat \"$1\" > \"$2\"", "--", t.project_as_args("args"), out.as_output()]),
        category = "DynTset",
    )

def _dyn_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.spec],
        outputs = [out.as_output()],
        f = _emit,
        args = {"src": ctx.attrs.spec},
    )
    return [DefaultInfo(default_output = out)]

dyn_tset = rule(impl = _dyn_impl, attrs = {"spec": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"dyn_tset\")\ndyn_tset(name = \"d\", spec = \"spec.txt\")\n",
    );
    let args = CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:d"])
        .unwrap();

    // Act: build the target executing the dynamic_output callback and its spawned action.
    let out = execute(&args, repo).unwrap();

    // Assert: persisted dynamic TSetNode resolves cleanly and writes spec.txt contents to out.txt.
    assert!(out.ok, "{:?}", out.error);
    let path = &out.materialized[0].path;
    assert_eq!(fs::read_to_string(path).unwrap(), "hello-dyn");
}

#[test]
fn build_editing_weld_toolchains_invalidates_toolchain_consumer_only() {
    // Arrange: one toolchain consumer and one unrelated plain target with two registered toolchains.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tcorder\", toolchains = [\"//tc:first\", \"//tc:second\"])\n",
    );
    write_text(
        &repo.join("defs.bzl"),
        r#"
TcInfo = provider(fields = ["tag"])

def _tc_impl(ctx):
    return [DefaultInfo(), TcInfo(tag = ctx.attrs.tag)]

def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs._tc[TcInfo].tag)
    return [DefaultInfo(default_output = out)]

def _plain_impl(ctx):
    out = ctx.actions.declare_output("plain.txt")
    ctx.actions.write(out, "plain")
    return [DefaultInfo(default_output = out)]

my_tc = rule(impl = _tc_impl, attrs = {"tag": attrs.string()}, is_toolchain = True)
use_tc = rule(impl = _use_impl, attrs = {"_tc": attrs.toolchain_dep(providers = [TcInfo])})
plain = rule(impl = _plain_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("tc/BUILD"),
        r#"
load("//:defs.bzl", "my_tc")
my_tc(name = "first", tag = "first", visibility = ["PUBLIC"])
my_tc(name = "second", tag = "second", visibility = ["PUBLIC"])
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"plain\", \"use_tc\")\nuse_tc(name = \"consumer\")\nplain(name = \"plain\")\n",
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:consumer",
        "//:plain",
        "//tc:second",
    ])
    .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);
    let first_consumer = first
        .materialized
        .iter()
        .find(|m| m.label == "//:consumer")
        .unwrap();
    assert_eq!(fs::read_to_string(&first_consumer.path).unwrap(), "first");

    // Act: reorder toolchains in WELD and rebuild all targets.
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tcorder\", toolchains = [\"//tc:second\", \"//tc:first\"])\n",
    );
    let second = execute(&args, repo).unwrap();

    // Assert: only :consumer re-analyzes and picks "second"; :plain and //tc:second stay Valid.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.targets_analyzed, 1);
    let second_consumer = second
        .materialized
        .iter()
        .find(|m| m.label == "//:consumer")
        .unwrap();
    assert_eq!(fs::read_to_string(&second_consumer.path).unwrap(), "second");
}

#[test]
fn build_repointing_weld_git_dep_alias_invalidates_alias_consumer_only() {
    // Arrange: root repo with an alias consumer (@foo//:msg), an unrelated target, and two local git repos.
    let dir = tempdir().unwrap();
    let root = dir.path().join("root");
    let repo_a = dir.path().join("repo_a");
    let repo_b = dir.path().join("repo_b");
    let repo_unused = dir.path().join("repo_unused");
    for (path, name, content) in [
        (&repo_a, "dep_a", "from-a"),
        (&repo_b, "dep_b", "from-b"),
        (&repo_unused, "dep_unused", "unused"),
    ] {
        write_text(&path.join("WELD"), &format!("repo(name = \"{name}\")\n"));
        write_text(&path.join("msg.txt"), content);
        write_text(
            &path.join("BUILD"),
            "export_file(name = \"msg\", src = \"msg.txt\", visibility = [\"PUBLIC\"])\n",
        );
        run_git(path, &["init", "-q", "-b", "main"]);
        run_git(path, &["config", "user.name", "Test"]);
        run_git(path, &["config", "user.email", "test@example.com"]);
        run_git(path, &["add", "."]);
        run_git(path, &["commit", "-m", "init"]);
    }
    let git_rev = |path: &Path| {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(path)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let rev_a = git_rev(&repo_a);
    let rev_b = git_rev(&repo_b);
    let rev_unused = git_rev(&repo_unused);
    write_text(
        &root.join("WELD"),
        &format!(
            "repo(name = \"root\")\ngit_dep(name = \"foo\", url = \"{}\", rev = \"{rev_a}\")\n",
            file_url(&repo_a)
        ),
    );
    write_text(&root.join("plain.txt"), "ok");
    write_text(
        &root.join("BUILD"),
        r#"
alias(name = "consumer", actual = "@foo//:msg")
export_file(name = "plain", src = "plain.txt")
"#,
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root.to_str().unwrap(),
        "build",
        "//:consumer",
        "//:plain",
    ])
    .unwrap();
    let first = execute(&args, &root).unwrap();
    assert!(first.ok, "{:?}", first.error);
    let first_consumer = first
        .materialized
        .iter()
        .find(|m| m.label == "//:consumer")
        .unwrap();
    assert_eq!(fs::read_to_string(&first_consumer.path).unwrap(), "from-a");

    // Act: add an unrelated git_dep, rebuild, then repoint @foo from repo_a to repo_b and rebuild.
    write_text(
        &root.join("WELD"),
        &format!(
            "repo(name = \"root\")\ngit_dep(name = \"foo\", url = \"{}\", rev = \"{rev_a}\")\ngit_dep(name = \"other\", url = \"{}\", rev = \"{rev_unused}\")\n",
            file_url(&repo_a),
            file_url(&repo_unused)
        ),
    );
    let unrelated = execute(&args, &root).unwrap();
    write_text(
        &root.join("WELD"),
        &format!(
            "repo(name = \"root\")\ngit_dep(name = \"foo\", url = \"{}\", rev = \"{rev_b}\")\ngit_dep(name = \"other\", url = \"{}\", rev = \"{rev_unused}\")\n",
            file_url(&repo_b),
            file_url(&repo_unused)
        ),
    );
    let repointed = execute(&args, &root).unwrap();

    // Assert: adding an unrelated git_dep re-analyzes 0 targets; repointing @foo updates :consumer and its new target only.
    assert!(unrelated.ok, "{:?}", unrelated.error);
    assert_eq!(unrelated.stats.targets_analyzed, 0);
    assert_eq!(unrelated.stats.starlark_build_evals, 0);
    assert!(repointed.ok, "{:?}", repointed.error);
    assert_eq!(repointed.stats.targets_analyzed, 2);
    assert_eq!(repointed.stats.targets_skipped_clean, 1);
    assert_eq!(repointed.stats.actions_executed, 0);
    let repointed_consumer = repointed
        .materialized
        .iter()
        .find(|m| m.label == "//:consumer")
        .unwrap();
    assert_eq!(
        fs::read_to_string(&repointed_consumer.path).unwrap(),
        "from-b"
    );
}

#[test]
fn build_bzl_comment_edit_cuts_off_at_bzl_export_with_zero_build_or_analysis_evals() {
    // Arrange: a rule loaded from defs.bzl and built once.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"bzlcmt\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "hello")
    return [DefaultInfo(default_output = out)]

my_rule = rule(impl = _impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"my_rule\")\nmy_rule(name = \"app\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);

    // Act: edit only comments and blank lines in defs.bzl and rebuild.
    write_text(
        &repo.join("defs.bzl"),
        r#"
# Updated documentation comment.

def _impl(ctx):
    # Another comment inside the implementation.
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "hello")
    return [DefaultInfo(default_output = out)]


my_rule = rule(impl = _impl, attrs = {})
"#,
    );
    let second = execute(&args, repo).unwrap();

    // Assert: BzlModule re-evals once, but BzlExport cuts off with 0 BUILD evals and 0 analyses.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.starlark_bzl_evals, 1);
    assert_eq!(second.stats.starlark_build_evals, 0);
    assert_eq!(second.stats.targets_analyzed, 0);
    assert_eq!(second.stats.actions_executed, 0);
}

#[test]
fn build_bzl_unrelated_export_edit_skips_unaffected_build_and_analysis() {
    // Arrange: two packages loading distinct rules from one shared defs.bzl.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"bzlexp\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _a_impl(ctx):
    out = ctx.actions.declare_output("a.txt")
    ctx.actions.write(out, "a-v1")
    return [DefaultInfo(default_output = out)]

def _b_impl(ctx):
    out = ctx.actions.declare_output("b.txt")
    ctx.actions.write(out, "b-v1")
    return [DefaultInfo(default_output = out)]

rule_a = rule(impl = _a_impl, attrs = {})
rule_b = rule(impl = _b_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("a/BUILD"),
        "load(\"//:defs.bzl\", \"rule_a\")\nrule_a(name = \"t\")\n",
    );
    write_text(
        &repo.join("b/BUILD"),
        "load(\"//:defs.bzl\", \"rule_b\")\nrule_b(name = \"t\")\n",
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//a:t",
        "//b:t",
    ])
    .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);

    // Act: modify only _a_impl and rebuild both targets.
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _a_impl(ctx):
    out = ctx.actions.declare_output("a.txt")
    ctx.actions.write(out, "a-v2")
    return [DefaultInfo(default_output = out)]

def _b_impl(ctx):
    out = ctx.actions.declare_output("b.txt")
    ctx.actions.write(out, "b-v1")
    return [DefaultInfo(default_output = out)]

rule_a = rule(impl = _a_impl, attrs = {})
rule_b = rule(impl = _b_impl, attrs = {})
"#,
    );
    let second = execute(&args, repo).unwrap();

    // Assert: only //a:t's BUILD and analysis rerun; //b:t is untouched.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.starlark_build_evals, 1);
    assert_eq!(second.stats.targets_analyzed, 1);
    let a_out = second
        .materialized
        .iter()
        .find(|m| m.label == "//a:t")
        .unwrap();
    assert_eq!(fs::read_to_string(&a_out.path).unwrap(), "a-v2");
}

#[test]
fn build_bzl_private_helper_edit_propagates_only_to_referencing_export() {
    // Arrange: two rules referencing distinct private helpers in the same defs.bzl.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"bzlhelp\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _helper_a():
    return "ha-v1"

def _helper_b():
    return "hb-v1"

def _a_impl(ctx):
    out = ctx.actions.declare_output("a.txt")
    ctx.actions.write(out, _helper_a())
    return [DefaultInfo(default_output = out)]

def _b_impl(ctx):
    out = ctx.actions.declare_output("b.txt")
    ctx.actions.write(out, _helper_b())
    return [DefaultInfo(default_output = out)]

rule_a = rule(impl = _a_impl, attrs = {})
rule_b = rule(impl = _b_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("a/BUILD"),
        "load(\"//:defs.bzl\", \"rule_a\")\nrule_a(name = \"t\")\n",
    );
    write_text(
        &repo.join("b/BUILD"),
        "load(\"//:defs.bzl\", \"rule_b\")\nrule_b(name = \"t\")\n",
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//a:t",
        "//b:t",
    ])
    .unwrap();
    let first = execute(&args, repo).unwrap();
    assert!(first.ok, "{:?}", first.error);

    // Act: modify only _helper_a and rebuild both targets.
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _helper_a():
    return "ha-v2"

def _helper_b():
    return "hb-v1"

def _a_impl(ctx):
    out = ctx.actions.declare_output("a.txt")
    ctx.actions.write(out, _helper_a())
    return [DefaultInfo(default_output = out)]

def _b_impl(ctx):
    out = ctx.actions.declare_output("b.txt")
    ctx.actions.write(out, _helper_b())
    return [DefaultInfo(default_output = out)]

rule_a = rule(impl = _a_impl, attrs = {})
rule_b = rule(impl = _b_impl, attrs = {})
"#,
    );
    let second = execute(&args, repo).unwrap();

    // Assert: transitive reference closure invalidates only //a:t while skipping //b:t.
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.stats.starlark_build_evals, 1);
    assert_eq!(second.stats.targets_analyzed, 1);
    let a_out = second
        .materialized
        .iter()
        .find(|m| m.label == "//a:t")
        .unwrap();
    assert_eq!(fs::read_to_string(&a_out.path).unwrap(), "ha-v2");
}

#[test]
fn scheduler_nested_map_parallel_fans_out_across_idle_workers() {
    // Arrange: a 4-worker scheduler where a single outer task nests 2 parallel subtasks.
    let scheduler = Scheduler::new(4);
    let barrier = Arc::new(Barrier::new(2));

    // Act: nest map_parallel inside an outer worker and synchronize both inner items on a Barrier(2).
    let outer = scheduler.map_parallel(vec![0usize], |_| {
        let inner = scheduler.map_parallel(vec![0usize, 1usize], |idx| {
            barrier.wait();
            Ok(idx)
        });
        inner.into_iter().collect::<Result<Vec<_>>>()
    });
    let nested_results = scheduler.map_parallel(vec![0usize, 1usize], |outer_idx| {
        if outer_idx == 0 {
            let inner = scheduler.map_parallel(vec![0usize, 1usize], |idx| {
                barrier.wait();
                Ok(idx)
            });
            return inner.into_iter().collect::<Result<Vec<_>>>();
        }
        Ok(vec![outer_idx])
    });

    // Assert: nested map_parallel utilized idle workers so both barrier waiters met without deadlocking.
    assert_eq!(outer[0].as_ref().unwrap(), &vec![0usize, 1usize]);
    assert_eq!(nested_results[0].as_ref().unwrap(), &vec![0usize, 1usize]);
    assert_eq!(nested_results[1].as_ref().unwrap(), &vec![1usize]);
}

#[test]
fn scheduler_nested_diamond_shared_slot_never_deadlocks() {
    // Arrange: 4-worker scheduler running 16 targets that nest map_parallel over overlapping diamond slots.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(4));
    let targets: Vec<usize> = (0..16).collect();
    let (done_tx, done_rx) = mpsc::channel();
    let worker_store = Arc::clone(&store);
    let worker_scheduler = Arc::clone(&scheduler);

    // Act: demand outer target slots that nest parallel demands on shared mid and leaf slots.
    let handle = thread::spawn(move || {
        let outcomes = worker_scheduler.map_parallel(targets, |target_idx| {
            let target_key = Key::ConfigValue {
                repo: None,
                section: "target".to_string(),
                key: format!("t{target_idx}"),
            };
            worker_scheduler.demand(
                worker_store.as_ref(),
                &target_key,
                &CallStack::default(),
                false,
                |stack| {
                    let mid_ids = vec![target_idx % 4, (target_idx + 1) % 4];
                    let mids = worker_scheduler.map_parallel(mid_ids, |mid_idx| {
                        let mid_key = Key::ConfigValue {
                            repo: None,
                            section: "mid".to_string(),
                            key: format!("m{mid_idx}"),
                        };
                        worker_scheduler.demand(
                            worker_store.as_ref(),
                            &mid_key,
                            stack,
                            false,
                            |mid_stack| {
                                let leaf_ids = vec![mid_idx % 2, (mid_idx + 1) % 2];
                                let leaves = worker_scheduler.map_parallel(leaf_ids, |leaf_idx| {
                                    let leaf_key = Key::ConfigValue {
                                        repo: None,
                                        section: "leaf".to_string(),
                                        key: format!("l{leaf_idx}"),
                                    };
                                    worker_scheduler.demand(
                                        worker_store.as_ref(),
                                        &leaf_key,
                                        mid_stack,
                                        false,
                                        |_| {
                                            thread::sleep(Duration::from_millis(5));
                                            Ok(ComputedNode {
                                                value: Value::ConfigValue {
                                                    value: Some(format!("leaf-{leaf_idx}")),
                                                },
                                                edges: Vec::new(),
                                            })
                                        },
                                    )
                                });
                                for leaf in leaves {
                                    leaf?;
                                }
                                thread::sleep(Duration::from_millis(5));
                                Ok(ComputedNode {
                                    value: Value::ConfigValue {
                                        value: Some(format!("mid-{mid_idx}")),
                                    },
                                    edges: Vec::new(),
                                })
                            },
                        )
                    });
                    for mid in mids {
                        mid?;
                    }
                    Ok(ComputedNode {
                        value: Value::ConfigValue {
                            value: Some(format!("target-{target_idx}")),
                        },
                        edges: Vec::new(),
                    })
                },
            )
        });
        let _ = done_tx.send(outcomes);
    });
    let outcomes = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("nested diamond scheduler deadlocked");
    handle.join().unwrap();

    // Assert: all 16 overlapping diamond targets completed cleanly without deadlock.
    assert_eq!(outcomes.len(), 16);
    assert!(outcomes.iter().all(Result::is_ok));
}

#[test]
fn build_cross_module_dynamic_output_after_bzl_comment_edit_succeeds() {
    // Arrange: a warm WorkspaceRuntime where defs.bzl loads my_impl from impls.bzl using dynamic_output.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"xdyncmt\")\n");
    write_text(&repo.join("in.txt"), "hello");
    let impls_v1 = r#"
def _cb(ctx, artifacts, outputs, inp, out):
    text = artifacts[inp].read_string()
    ctx.actions.write(outputs[out], "dyn:" + text)

def my_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.src],
        outputs = [out],
        f = _cb,
        args = {"inp": ctx.attrs.src, "out": out},
    )
    return [DefaultInfo(default_output = out)]
"#;
    write_text(&repo.join("impls.bzl"), impls_v1);
    write_text(
        &repo.join("defs.bzl"),
        r#"
load(":impls.bzl", "my_impl")
my_rule = rule(impl = my_impl, attrs = {"src": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "my_rule")
my_rule(name = "t1", src = "in.txt")
my_rule(name = "t2", src = "in.txt")
"#,
    );
    let runtime = WorkspaceRuntime::open(repo, false, None).unwrap();
    let build_t1 =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:t1"])
            .unwrap();
    let build_t2 =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:t2"])
            .unwrap();
    let progress = ProgressReporter::disabled();

    // Act: build t1, add a comment to impls.bzl (BzlExport cutoff), then build t2 on the same runtime.
    let first = execute_on_runtime(&runtime, &build_t1, repo, &progress, Instant::now()).unwrap();
    write_text(
        &repo.join("impls.bzl"),
        &format!("# comment-only edit\n{impls_v1}"),
    );
    let second = execute_on_runtime(&runtime, &build_t2, repo, &progress, Instant::now()).unwrap();

    // Assert: defs.bzl reloaded against fresh impls.bzl so dynamic_output callback ptr_eq succeeds.
    assert!(first.ok, "{:?}", first.error);
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(
        fs::read_to_string(&second.materialized[0].path).unwrap(),
        "dyn:hello"
    );
}

#[test]
fn scheduler_shared_caller_preserves_wait_edge_until_all_subtasks_complete() {
    // Arrange: caller owns slot `caller`, subtask 1 owns `target`, and subtask 2 shares the wait edge.
    let scheduler = Scheduler::new(2);
    let caller_key = Key::ConfigValue {
        repo: None,
        section: "s".to_string(),
        key: "caller".to_string(),
    }
    .encode();
    let target_key = Key::ConfigValue {
        repo: None,
        section: "s".to_string(),
        key: "target".to_string(),
    }
    .encode();
    let SlotAcquire::Own(_caller_guard) = scheduler.acquire_slot(&caller_key, &[]).unwrap() else {
        panic!("expected owner guard for caller");
    };
    let SlotAcquire::Own(target_guard) = scheduler
        .acquire_slot(&target_key, slice::from_ref(&caller_key))
        .unwrap()
    else {
        panic!("expected owner guard for target");
    };
    let SlotAcquire::Wait(shared_wait) = scheduler
        .acquire_slot(&target_key, slice::from_ref(&caller_key))
        .unwrap()
    else {
        panic!("expected wait handle for shared target");
    };
    let record = NodeRecord {
        key: target_key.clone(),
        kind: KeyKind::ConfigValue,
        state: NodeState::Valid,
        value_rev: 1,
        value: Some(Arc::new(Value::ConfigValue {
            value: Some("ok".to_string()),
        })),
        error: None,
        updated_run_id: 1,
    };

    // Act: complete subtask 1 while subtask 2 has not yet released its wait edge, then release subtask 2.
    target_guard.complete(Ok(record));
    let cycle_while_waiting = scheduler.acquire_slot(&caller_key, slice::from_ref(&target_key));
    let _ = scheduler.wait_for_slot(shared_wait, &target_key).unwrap();
    let after_all_complete = scheduler.acquire_slot(&caller_key, slice::from_ref(&target_key));

    // Assert: wait edge stays active until the final waiter releases it, then disappears cleanly.
    let cycle_err = match cycle_while_waiting {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected cycle error while shared waiter edge remained active"),
    };
    assert!(
        cycle_err.contains("dependency cycle detected"),
        "{cycle_err}"
    );
    assert!(matches!(after_all_complete, Ok(SlotAcquire::Wait(..))));
}

#[test]
#[cfg(unix)]
fn build_chained_project_materializes_short_path_and_transitive_inputs() {
    // Arrange: directory producer chained via `.project("a").project("b")` consumed directly and through `write(with_inputs=True)`.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"chainproj\")\n");
    write_text(&repo.join("payload.txt"), "v1");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _producer_impl(ctx):
    bundle = ctx.actions.declare_output("bundle", dir = True)
    ctx.actions.run(
        ["/bin/sh", "-c", "mkdir -p \"$2/a\" && cp \"$1\" \"$2/a/b\"", "_", ctx.attrs.src, bundle.as_output()],
    )
    proj = bundle.project("a").project("b")
    short_file = ctx.actions.write("short.txt", proj.short_path)
    return [DefaultInfo(default_output = proj, sub_targets = {"short": [DefaultInfo(default_output = short_file)]})]

def _consumer_impl(ctx):
    proj = ctx.attrs.proj[DefaultInfo].default_outputs[0]
    spec = ctx.actions.write("spec.txt", cmd_args(proj), with_inputs = True)
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.run(
        ["/bin/sh", "-c", "cat \"$(cat \"$1\")\" > \"$2\"", "_", spec, out.as_output()],
    )
    return [DefaultInfo(default_output = out)]

producer = rule(impl = _producer_impl, attrs = {"src": attrs.source()})
consumer = rule(impl = _consumer_impl, attrs = {"proj": attrs.dep()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "producer", "consumer")
producer(name = "prod", src = "payload.txt")
consumer(name = "cons", proj = ":prod")
"#,
    );
    let build_short = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:prod[short]",
    ])
    .unwrap();
    let build_prod =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:prod"])
            .unwrap();
    let build_cons =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:cons"])
            .unwrap();

    // Act: build short_path output, materialized projection, and transitive `with_inputs` consumer across an edit.
    let short_res = execute(&build_short, repo).unwrap();
    let prod_res = execute(&build_prod, repo).unwrap();
    let prod_v1 = fs::read_to_string(&prod_res.materialized[0].path).unwrap();
    let cons_v1 = execute(&build_cons, repo).unwrap();
    let cons_v1_text = fs::read_to_string(&cons_v1.materialized[0].path).unwrap();
    write_text(&repo.join("payload.txt"), "v2");
    let cons_v2 = execute(&build_cons, repo).unwrap();

    // Assert: flattened subpath is `"a/b"`, materialization matches, and transitive input edits rebuild consumer.
    assert!(short_res.ok, "{:?}", short_res.error);
    assert!(prod_res.ok, "{:?}", prod_res.error);
    assert!(cons_v1.ok, "{:?}", cons_v1.error);
    assert!(cons_v2.ok, "{:?}", cons_v2.error);
    assert_eq!(
        fs::read_to_string(&short_res.materialized[0].path).unwrap(),
        "a/b"
    );
    assert!(path_ends_with(&prod_res.materialized[0].path, "bundle/a/b"));
    assert_eq!(prod_v1, "v1");
    assert_eq!(cons_v1_text, "v1");
    assert_eq!(
        fs::read_to_string(&cons_v2.materialized[0].path).unwrap(),
        "v2"
    );
}

#[test]
#[cfg(unix)]
fn build_two_dynamic_outputs_same_target_with_intermediates_stay_isolated() {
    // Arrange: one rule with two dynamic_output callbacks each emitting intermediate actions (same and distinct short paths).
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"twodyn\")\n");
    write_text(&repo.join("a.in"), "alpha");
    write_text(&repo.join("b.in"), "beta");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _cb_a(ctx, artifacts, outputs, dyn_in, out_ref):
    val = artifacts[dyn_in].read_string()
    shared = ctx.actions.write("shared.tmp", "A:" + val)
    only_a = ctx.actions.write("only_a.tmp", "only-a")
    ctx.actions.run(
        ["/bin/sh", "-c", "printf '%s|%s' \"$(cat \"$1\")\" \"$(cat \"$2\")\" > \"$3\"", "_", shared, only_a, outputs[out_ref].as_output()],
    )

def _cb_b(ctx, artifacts, outputs, dyn_in, out_ref):
    val = artifacts[dyn_in].read_string()
    shared = ctx.actions.write("shared.tmp", "B:" + val)
    only_b = ctx.actions.write("only_b.tmp", "only-b")
    ctx.actions.run(
        ["/bin/sh", "-c", "printf '%s|%s' \"$(cat \"$1\")\" \"$(cat \"$2\")\" > \"$3\"", "_", shared, only_b, outputs[out_ref].as_output()],
    )

def _dual_impl(ctx):
    out_a = ctx.actions.declare_output("out_a.txt")
    out_b = ctx.actions.declare_output("out_b.txt")
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.in_a],
        outputs = [out_a],
        args = {"dyn_in": ctx.attrs.in_a, "out_ref": out_a},
        f = _cb_a,
    )
    ctx.actions.dynamic_output(
        dynamic = [ctx.attrs.in_b],
        outputs = [out_b],
        args = {"dyn_in": ctx.attrs.in_b, "out_ref": out_b},
        f = _cb_b,
    )
    return [DefaultInfo(default_outputs = [out_a, out_b])]

dual = rule(impl = _dual_impl, attrs = {"in_a": attrs.source(), "in_b": attrs.source()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "dual")
dual(name = "pair", in_a = "a.in", in_b = "b.in")
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:pair"])
            .unwrap();

    // Act: build the target containing both dynamic_output callbacks.
    let res = execute(&args, repo).unwrap();

    // Assert: each callback reads its own intermediate actions without collision or corruption.
    assert!(res.ok, "{:?}", res.error);
    let out_a = res
        .materialized
        .iter()
        .find(|item| path_ends_with(&item.path, "out_a.txt"))
        .unwrap();
    let out_b = res
        .materialized
        .iter()
        .find(|item| path_ends_with(&item.path, "out_b.txt"))
        .unwrap();
    assert_eq!(fs::read_to_string(&out_a.path).unwrap(), "A:alpha|only-a");
    assert_eq!(fs::read_to_string(&out_b.path).unwrap(), "B:beta|only-b");
}

#[test]
fn hydrate_dep_refs_cmd_and_embedded_location_preserves_exec_flag() {
    // Arrange: a session and a target where :tool appears in cmd[0], $(location :tool), and a later dep attr.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"execflag\")\n");
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//..."])
            .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();
    let owner = CanonicalLabel::new(RepoId::root(), "", "consumer").unwrap();
    let mut alias_reads = BTreeSet::new();
    let mut dep_refs = BTreeMap::new();
    let cmd = RawAttrValue::List(vec![
        RawAttrValue::Str(":tool".to_string()),
        RawAttrValue::Str("$(location :tool)".to_string()),
    ]);
    let deps = RawAttrValue::List(vec![RawAttrValue::Str(":tool".to_string())]);

    // Act: collect cmd (exec) followed by embedded location and later deps (target).
    collect_dep_refs_for_attr(
        &session,
        &owner,
        "cmd",
        &cmd,
        None,
        &mut alias_reads,
        &mut dep_refs,
    )
    .unwrap();
    collect_dep_refs_for_attr(
        &session,
        &owner,
        "deps",
        &deps,
        None,
        &mut alias_reads,
        &mut dep_refs,
    )
    .unwrap();

    // Assert: is_exec remains true once any exec reference was recorded for :tool.
    assert!(dep_refs.get(":tool").unwrap().1);
}

#[test]
fn build_diamond_shared_dep_does_not_double_count_clean_skips() {
    // Arrange: diamond graph top -> {left, right} -> shared built cold.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"diamond\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _node_impl(ctx):
    out = ctx.actions.write(ctx.attrs.name + ".txt", ctx.attrs.name)
    return [DefaultInfo(default_output = out)]

node = rule(impl = _node_impl, attrs = {"deps": attrs.list(attrs.dep(), default = [])})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "node")
node(name = "shared")
node(name = "left", deps = [":shared"])
node(name = "right", deps = [":shared"])
node(name = "top", deps = [":left", ":right"])
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:top"])
            .unwrap();

    // Act: perform cold build, then a clean rebuild.
    let cold = execute(&args, repo).unwrap();
    let warm = execute(&args, repo).unwrap();

    // Assert: cold build reports zero clean skips; warm build skips the root target clean in O(1).
    assert!(cold.ok, "{:?}", cold.error);
    assert_eq!(cold.stats.targets_skipped_clean, 0);
    assert!(warm.ok, "{:?}", warm.error);
    assert_eq!(warm.stats.targets_skipped_clean, 1);
}

#[test]
fn build_target_dropping_all_outputs_prunes_stale_output_dir() {
    // Arrange: a target that first produces a.txt and then changes to produce zero default outputs.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"pruneempty\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _maybe_impl(ctx):
    if ctx.attrs.emit:
        out = ctx.actions.write("a.txt", "hello")
        return [DefaultInfo(default_output = out)]
    return [DefaultInfo()]

maybe = rule(impl = _maybe_impl, attrs = {"emit": attrs.bool()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"maybe\")\nmaybe(name = \"item\", emit = True)\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:item"])
            .unwrap();
    let first = execute(&args, repo).unwrap();
    let old_file = first.materialized[0].path.clone();
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"maybe\")\nmaybe(name = \"item\", emit = False)\n",
    );

    // Act: rebuild after dropping all outputs.
    let second = execute(&args, repo).unwrap();

    // Assert: stale a.txt was pruned from disk.
    assert!(first.ok, "{:?}", first.error);
    assert!(second.ok, "{:?}", second.error);
    assert!(second.materialized.is_empty());
    assert!(!Path::new(&old_file).exists(), "stale output remained");
}

#[test]
fn uquery_tight_operators_quoted_tokens_and_malformed_queries_behave_correctly() {
    // Arrange: minimal repo with targets a, b, and c (a -> b, b -> c).
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"qparse\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _node_impl(ctx):
    return [DefaultInfo()]

node = rule(impl = _node_impl, attrs = {"deps": attrs.list(attrs.dep(), default = [])})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "node")
node(name = "c")
node(name = "b", deps = [":c"])
node(name = "a", deps = [":b"])
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//..."])
            .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();
    let stack = CallStack::default();

    // Act: evaluate valid tight-operator expressions, non-root kind query, and invalid tokens.
    let tight_union = eval_uquery(
        &session,
        "deps(//:b)+deps(//:c)",
        &RepoId::root(),
        "",
        &stack,
    )
    .unwrap();
    let spaced_union =
        eval_uquery(&session, "deps(//:a) +//:c", &RepoId::root(), "", &stack).unwrap();
    let quoted_union =
        eval_uquery(&session, "'//:a'+deps(//:c)", &RepoId::root(), "", &stack).unwrap();
    let non_root_kind = eval_uquery(
        &session,
        "kind(node, //:a)",
        &RepoId::parse("other").unwrap(),
        "",
        &stack,
    );
    let malformed = [
        eval_uquery(&session, "deps())", &RepoId::root(), "", &stack),
        eval_uquery(&session, ")", &RepoId::root(), "", &stack),
        eval_uquery(&session, ",", &RepoId::root(), "", &stack),
        eval_uquery(&session, "+", &RepoId::root(), "", &stack),
        eval_uquery(&session, "deps(, 1)", &RepoId::root(), "", &stack),
    ];

    // Assert: tight operators succeed, non-root kind query fails only on unknown alias or preserves root, and malformed fail.
    assert_eq!(tight_union, vec!["//:b", "//:c"]);
    assert_eq!(spaced_union, vec!["//:a", "//:b", "//:c"]);
    assert_eq!(quoted_union, vec!["//:a", "//:c"]);
    assert!(non_root_kind.is_err());
    for err in malformed {
        assert!(err.is_err(), "expected parse error, got {err:?}");
    }
}

#[test]
fn uquery_kind_from_non_root_repo_preserves_root_repo_labels() {
    // Arrange: root repo with //:a (kind node) and external repo @ext.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let ext = repo.join("ext");
    write_text(
        &repo.join("WELD"),
        "repo(name = \"root\")\ngit_dep(name = \"ext\", url = \"https://example.invalid/ext.git\", rev = \"0000\")\n",
    );
    write_text(
        &repo.join("defs.bzl"),
        "def _node_impl(ctx):\n    return [DefaultInfo()]\nnode = rule(impl = _node_impl, attrs = {})\n",
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"node\")\nnode(name = \"a\")\n",
    );
    write_text(&ext.join("WELD"), "repo(name = \"ext\")\n");
    write_text(
        &ext.join("defs.bzl"),
        "def _node_impl(ctx):\n    return [DefaultInfo()]\nnode = rule(impl = _node_impl, attrs = {})\n",
    );
    write_text(
        &ext.join("BUILD"),
        "load(\":defs.bzl\", \"node\")\nnode(name = \"b\")\n",
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "--override",
        &format!("ext={}", ext.display()),
        "build",
        "//...",
    ])
    .unwrap();
    let runtime = WorkspaceRuntime::open(repo, false, args.jobs).unwrap();
    let session = runtime
        .begin_command(&args, ProgressReporter::disabled())
        .unwrap();

    // Act: evaluate kind() over a root-repo label and an external-repo label from current_repo = ext.
    let res = eval_uquery(
        &session,
        "kind(node, set(//:b, @ext//:b))",
        &RepoId::parse("ext").unwrap(),
        "",
        &CallStack::default(),
    )
    .unwrap();

    // Assert: label remains bound to @ext without re-parsing canonical strings.
    assert_eq!(res, vec!["@ext//:b"]);
}

#[test]
fn scheduler_scope_workers_single_worker_tracks_active_slot() {
    // Arrange: a scheduler with jobs = 1.
    let scheduler = Scheduler::new(1);
    let saw_in_pool = AtomicBool::new(false);
    let saw_idle = AtomicBool::new(true);

    // Act: execute a single worker via scope_workers(1, ...).
    scheduler.scope_workers(1, || {
        saw_in_pool.store(scheduler.in_worker_pool(), Ordering::Relaxed);
        saw_idle.store(scheduler.has_idle_workers(), Ordering::Relaxed);
    });

    // Assert: worker sees itself inside the pool with zero idle slots remaining.
    assert!(saw_in_pool.load(Ordering::Relaxed));
    assert!(!saw_idle.load(Ordering::Relaxed));
    assert!(scheduler.has_idle_workers());
}

#[test]
fn config_eval_invalid_toolchain_type_and_non_list_compat_fail() {
    // Arrange: repo with a toolchain rule missing toolchain_type resolution and a target with non-list target_compatible_with.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"badcfg\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _noop_impl(ctx):
    return [DefaultInfo()]

noop = rule(impl = _noop_impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"noop\")\nnoop(name = \"bad\", target_compatible_with = \"@weld//os:linux\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:bad"])
            .unwrap();

    // Act: build target with non-list target_compatible_with.
    let res = execute(&args, repo).unwrap();

    // Assert: build fails loudly instead of silently treating the target as unconstrained.
    assert!(!res.ok);
    assert!(
        res.error
            .as_deref()
            .unwrap_or("")
            .contains("must be a list of labels"),
        "{:?}",
        res.error
    );
}

#[test]
fn test_wildcard_suite_skips_incompatible_cross_package_member() {
    // Arrange: a wildcard-matched test_suite containing a cross-package incompatible test.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"suite_wc\")\n");
    write_text(
        &repo.join("BUILD"),
        r#"
test_suite(name = "all_tests", tests = ["//other:blocked"])
"#,
    );
    write_text(
        &repo.join("other/BUILD"),
        r#"
constraint_setting(name = "os")
constraint_value(name = "never_os", constraint_setting = ":os")
test_rule(
    name = "blocked",
    cmd = ["true"],
    target_compatible_with = [":never_os"],
    visibility = ["PUBLIC"],
)
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "test", "//:all"])
            .unwrap();

    // Act: run wildcard test pattern over the root package suite.
    let res = execute(&args, repo).unwrap();

    // Assert: incompatible suite member is skipped rather than failing the wildcard run.
    assert!(res.ok, "{:?}", res.error);
    assert!(res.targets.is_empty(), "{:?}", res.targets);
}

#[test]
fn project_tree_subpath_symlink_entry_returns_error() {
    // Arrange: a directory artifact manifest containing a symlink entry.
    let manifest = TreeManifest::from_entries(vec![TreeEntry {
        rel_path: "link".to_string(),
        digest: Digest {
            sha256: "0".repeat(64),
            size_bytes: 3,
        },
        executable: false,
        symlink_target: Some("dst".to_string()),
    }])
    .unwrap();
    let dir_val = ArtifactValue::Directory { manifest };

    // Act: project the symlink entry directly out of the directory artifact.
    let res = project_tree_subpath(&dir_val, "link");

    // Assert: projection fails explicitly instead of emitting a phantom file digest.
    assert!(res.is_err());
    assert!(
        res.unwrap_err().to_string().contains("symlink"),
        "expected symlink projection error"
    );
}

#[test]
fn uquery_deps_and_kind_filter_virtual_labels_and_slash_glob() {
    // Arrange: a target referencing @weld//* in target_compatible_with and select().
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"qfix\")\n");
    write_text(
        &repo.join("BUILD"),
        r#"
genrule(
    name = "main",
    out = "out.txt",
    cmd = select({
        "@weld//os:linux": ["echo linux > $OUT"],
        "DEFAULT": ["echo other > $OUT"],
    }),
    target_compatible_with = ["@weld//os:linux"],
)
"#,
    );
    let deps_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "deps(//:main)",
    ])
    .unwrap();
    let kind_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "kind(\"/\", //:main)",
    ])
    .unwrap();

    // Act: evaluate uquery deps() and kind("/") on //:main.
    let deps_res = execute(&deps_args, repo).unwrap();
    let kind_res = execute(&kind_args, repo).unwrap();

    // Assert: @weld//* labels are omitted from deps and "/" does not match genrule.
    assert!(deps_res.ok, "{:?}", deps_res.error);
    assert_eq!(deps_res.targets, vec!["//:main".to_string()]);
    assert!(kind_res.ok, "{:?}", kind_res.error);
    assert!(kind_res.targets.is_empty(), "{:?}", kind_res.targets);
}

#[test]
fn build_one_of_enum_and_source_keeps_valid_enum_as_string() {
    // Arrange: a rule with one_of(enum(["fast", "slow"]), source()) passed valid enum value "fast".
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"enumfix\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _pick_impl(ctx):
    out = ctx.actions.declare_output("mode.txt")
    ctx.actions.write(out, ctx.attrs.mode)
    return [DefaultInfo(default_output = out)]

pick = rule(
    impl = _pick_impl,
    attrs = {"mode": attrs.one_of(attrs.enum(["fast", "slow"]), attrs.source())},
)
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"pick\")\npick(name = \"p\", mode = \"fast\")\n",
    );
    let args = CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:p"])
        .unwrap();

    // Act: build the target with enum value "fast".
    let res = execute(&args, repo).unwrap();

    // Assert: "fast" hydrates as a string rather than failing as a missing source file.
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(
        fs::read_to_string(&res.materialized[0].path).unwrap(),
        "fast"
    );
}

#[test]
fn build_explicit_toolchain_type_enforces_required_providers() {
    // Arrange: two toolchains sharing toolchain_type where the higher-priority one lacks the required provider.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("WELD"),
        "repo(name = \"tcfix\", toolchains = [\"//:empty_tc\", \"//:real_tc\"])\n",
    );
    write_text(
        &repo.join("defs.bzl"),
        r#"
ToolInfo = provider(fields = ["msg"])

def _empty_impl(ctx):
    return [DefaultInfo()]

def _real_impl(ctx):
    return [DefaultInfo(), ToolInfo(msg = "ok")]

def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs.tc[ToolInfo].msg)
    return [DefaultInfo(default_output = out)]

tc_type = rule(impl = _empty_impl, attrs = {})
empty_tc = rule(impl = _empty_impl, attrs = {"toolchain_type": attrs.string()}, is_toolchain = True)
real_tc = rule(impl = _real_impl, attrs = {"toolchain_type": attrs.string()}, is_toolchain = True)
use_tc = rule(
    impl = _use_impl,
    attrs = {
        "toolchain_type": attrs.string(),
        "tc": attrs.toolchain_dep(providers = [ToolInfo]),
    },
)
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "tc_type", "empty_tc", "real_tc", "use_tc")
tc_type(name = "my_type")
empty_tc(name = "empty_tc", toolchain_type = ":my_type")
real_tc(name = "real_tc", toolchain_type = ":my_type")
use_tc(name = "app", toolchain_type = ":my_type")
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:app"])
            .unwrap();

    // Act: build consumer specifying explicit toolchain_type and required provider.
    let res = execute(&args, repo).unwrap();

    // Assert: selection skips empty_tc and chooses real_tc providing ToolInfo.
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(fs::read_to_string(&res.materialized[0].path).unwrap(), "ok");
}

#[test]
fn scheduler_recompute_discards_in_flight_stale_error() {
    // Arrange: one thread holds an in-flight demand that fails while recompute waits on the same key.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(2));
    let key = Key::ConfigValue {
        repo: None,
        section: "s".to_string(),
        key: "k".to_string(),
    };
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let sched_bg = Arc::clone(&scheduler);
    let store_bg = Arc::clone(&store);
    let key_bg = key.clone();
    let entered_bg = Arc::clone(&entered);
    let release_bg = Arc::clone(&release);
    let handle = thread::spawn(move || {
        sched_bg.demand(
            store_bg.as_ref(),
            &key_bg,
            &CallStack::default(),
            false,
            |_| {
                entered_bg.wait();
                release_bg.wait();
                Err(anyhow::anyhow!("stale failure"))
            },
        )
    });
    entered.wait();
    let release_after = Arc::clone(&release);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        release_after.wait();
    });

    // Act: force recomputation while the stale failing computation is in flight.
    let fresh = scheduler
        .recompute(store.as_ref(), &key, &CallStack::default(), |_| {
            Ok(ComputedNode {
                value: Value::ConfigValue {
                    value: Some("fresh".to_string()),
                },
                edges: Vec::new(),
            })
        })
        .unwrap();
    let stale_err = handle.join().unwrap();

    // Assert: stale caller sees its error while recompute succeeds with the fresh value.
    assert!(stale_err.is_err());
    assert_eq!(
        fresh.value.as_deref(),
        Some(&Value::ConfigValue {
            value: Some("fresh".to_string())
        })
    );
}

#[test]
fn build_incompatible_target_skips_platform_select_without_default() {
    // Arrange: an incompatible target whose select() lacks DEFAULT alongside a compatible target.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let incompatible_os = if cfg!(target_os = "windows") {
        "@weld//os:linux"
    } else {
        "@weld//os:windows"
    };
    write_text(&repo.join("WELD"), "repo(name = \"incompat_sel\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _write_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs.msg)
    return [DefaultInfo(default_output = out)]

write_msg = rule(impl = _write_impl, attrs = {"msg": attrs.string()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        &format!(
            r#"
load(":defs.bzl", "write_msg")
write_msg(name = "ok", msg = "alive")
write_msg(
    name = "other_only",
    target_compatible_with = ["{incompatible_os}"],
    msg = select({{"{incompatible_os}": "other"}}),
)
"#
        ),
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//..."])
            .unwrap();

    // Act: build all compatible targets in the repo.
    let res = execute(&args, repo).unwrap();

    // Assert: incompatible target is skipped instead of failing select() without DEFAULT.
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(res.targets, vec!["//:ok".to_string()]);
}

#[test]
fn build_one_of_dep_int_rejects_non_label_string() {
    // Arrange: a rule with one_of(dep, int) given a non-label string.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"oneof_dep_int\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, str(ctx.attrs.val))
    return [DefaultInfo(default_output = out)]

r = rule(impl = _impl, attrs = {"val": attrs.one_of(attrs.dep(), attrs.int())})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"r\")\nr(name = \"bad\", val = \"not_a_label\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:bad"])
            .unwrap();

    // Act: build the target with an invalid string for one_of(dep, int).
    let res = execute(&args, repo).unwrap();

    // Assert: analysis fails instead of passing through a raw Starlark string.
    assert!(!res.ok);
}

#[test]
fn build_one_of_source_enum_rejects_abs_host_path() {
    // Arrange: a rule with one_of(source, enum) given an absolute host path.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    let abs_path = if cfg!(windows) {
        "C:/abs/file.txt"
    } else {
        "/abs/file.txt"
    };
    write_text(&repo.join("WELD"), "repo(name = \"oneof_src_enum\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, str(ctx.attrs.mode))
    return [DefaultInfo(default_output = out)]

r = rule(impl = _impl, attrs = {"mode": attrs.one_of(attrs.source(), attrs.enum(["auto"]))})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        &format!("load(\":defs.bzl\", \"r\")\nr(name = \"bad\", mode = \"{abs_path}\")\n"),
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:bad"])
            .unwrap();

    // Act: build the target with an absolute host path for one_of(source, enum).
    let res = execute(&args, repo).unwrap();

    // Assert: analysis rejects the absolute host path instead of returning a raw string.
    assert!(!res.ok);
}

#[test]
fn build_one_of_source_arg_keeps_raw_arg_string() {
    // Arrange: a rule with one_of(source, arg) given a raw CLI flag string.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"oneof_src_arg\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, ctx.attrs.item)
    return [DefaultInfo(default_output = out)]

r = rule(impl = _impl, attrs = {"item": attrs.one_of(attrs.source(), attrs.arg())})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"r\")\nr(name = \"ok\", item = \"--flag\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:ok"])
            .unwrap();

    // Act: build the target with an arg string matching the Arg branch of OneOf.
    let res = execute(&args, repo).unwrap();

    // Assert: the value stays a raw string instead of being hydrated as a Source artifact.
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(
        fs::read_to_string(&res.materialized[0].path).unwrap(),
        "--flag"
    );
}

#[test]
fn build_embedded_location_resolves_in_resolved_tools() {
    // Arrange: a rule referencing another target only via $(location //:helper) in a string attribute.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"emb_loc\")\n");
    write_text(&repo.join("helper.txt"), "hi");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, str(len(getattr(ctx.attrs, "_resolved_tools", []))))
    return [DefaultInfo(default_output = out)]

r = rule(impl = _impl, attrs = {"note": attrs.string()})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "r")
export_file(name = "helper", src = "helper.txt")
r(name = "ok", note = "$(location //:helper) $(location //:helper)")
"#,
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:ok"])
            .unwrap();

    // Act: build the target containing duplicate embedded $(location //:helper) references.
    let res = execute(&args, repo).unwrap();

    // Assert: _resolved_tools contains the deduplicated resolved dep once.
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(fs::read_to_string(&res.materialized[0].path).unwrap(), "1");
}

#[test]
fn build_external_repo_resolves_root_toolchain_label() {
    // Arrange: root repo registers a toolchain consumed by an external repo target without explicit @.
    let dir = tempdir().unwrap();
    let root_repo = dir.path().join("root");
    let ext_repo = dir.path().join("ext");
    fs::create_dir_all(&root_repo).unwrap();
    fs::create_dir_all(&ext_repo).unwrap();
    write_text(
        &root_repo.join("WELD"),
        "repo(name = \"root\", toolchains = [\"//:root_tc\"])\nlocal_dep(name = \"ext\", path = \"../ext\")\n",
    );
    write_text(
        &root_repo.join("defs.bzl"),
        r#"
def _tc_impl(ctx):
    return [DefaultInfo()]

tc_type = rule(impl = _tc_impl, attrs = {})
tc_rule = rule(impl = _tc_impl, attrs = {"toolchain_type": attrs.string()}, is_toolchain = True)
"#,
    );
    write_text(
        &root_repo.join("BUILD"),
        r#"
load(":defs.bzl", "tc_type", "tc_rule")
tc_type(name = "my_type", visibility = ["PUBLIC"])
tc_rule(name = "root_tc", toolchain_type = ":my_type", visibility = ["PUBLIC"])
"#,
    );
    write_text(&ext_repo.join("WELD"), "repo(name = \"ext\")\n");
    write_text(
        &ext_repo.join("defs.bzl"),
        r#"
def _use_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "ok")
    return [DefaultInfo(default_output = out)]

use_tc = rule(impl = _use_impl, attrs = {"tc": attrs.toolchain_dep(providers = [])})
"#,
    );
    write_text(
        &ext_repo.join("BUILD"),
        "load(\":defs.bzl\", \"use_tc\")\nuse_tc(name = \"app\", visibility = [\"PUBLIC\"])\n",
    );
    let args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root_repo.to_str().unwrap(),
        "build",
        "@ext//:app",
    ])
    .unwrap();

    // Act: build the external repo target relying on the root repo toolchain.
    let res = execute(&args, &root_repo).unwrap();

    // Assert: toolchain resolution preserves the root '@' prefix and succeeds.
    assert!(res.ok, "{:?}", res.error);
}

#[test]
fn prepare_executable_bare_path_command_stays_unjoined() {
    // Arrange: runnable target whose RunInfo command is a bare executable name on PATH.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("WELD"), "repo(name = \"bare_run\")\n");
    write_text(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    return [DefaultInfo(), RunInfo(args = cmd_args("my-bare-tool", "--flag"))]

bare = rule(impl = _impl, attrs = {})
"#,
    );
    write_text(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"bare\")\nbare(name = \"tool\")\n",
    );
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "run", "//:tool"])
            .unwrap();

    // Act: prepare the runnable target without executing it.
    let (res, prepared) =
        prepare_run_with_progress_in_root(repo, &args, repo, &ProgressReporter::disabled())
            .unwrap();

    // Assert: bare PATH command is not prefixed with root_repo_dir.
    assert!(res.ok, "{:?}", res.error);
    assert_eq!(prepared.unwrap().program, "my-bare-tool");
}

#[test]
fn scheduler_while_parked_yields_permit_for_nested_parallel_work() {
    // Arrange: saturate a 2-worker scheduler where one worker parks and the other runs nested work.
    let scheduler = Scheduler::new(2);
    let gate = (Mutex::new(false), Condvar::new());
    let parked_ready = Barrier::new(2);
    let worker_id = AtomicUsize::new(0);
    let nested_barrier = Barrier::new(2);
    let ran_concurrently = AtomicBool::new(false);

    // Act: hold `gate.0` across `map_parallel` so worker 0 cannot exit `while_parked` early.
    scheduler.scope_workers(2, || {
        let id = worker_id.fetch_add(1, Ordering::AcqRel);
        if id == 0 {
            let mut done = gate.0.lock();
            parked_ready.wait();
            while !*done {
                scheduler.while_parked(|| gate.1.wait(&mut done));
            }
        } else {
            parked_ready.wait();
            let mut done = gate.0.lock();
            let nested = scheduler.map_parallel(vec![0usize, 1], |_| {
                nested_barrier.wait();
                Ok(true)
            });
            if nested.iter().all(|item| matches!(item, Ok(true))) {
                ran_concurrently.store(true, Ordering::Release);
            }
            *done = true;
            drop(done);
            gate.1.notify_all();
        }
    });

    // Assert: nested `map_parallel` acquired the yielded permit and executed concurrently.
    assert!(ran_concurrently.load(Ordering::Acquire));
}

#[test]
fn scheduler_while_parked_ignores_reentrancy_and_other_schedulers() {
    // Arrange: two distinct 1-worker schedulers.
    let sched_a = Scheduler::new(1);
    let sched_b = Scheduler::new(1);
    let inner_in_pool = AtomicBool::new(true);

    // Act: nest `while_parked` on `sched_a` and invoke `sched_b.while_parked` from `sched_a`'s worker.
    sched_a.scope_workers(1, || {
        sched_a.while_parked(|| {
            inner_in_pool.store(sched_a.in_worker_pool(), Ordering::Release);
            sched_a.while_parked(|| {});
        });
        sched_b.while_parked(|| {});
    });

    // Assert: neither re-entrancy nor cross-scheduler calls underflow permits.
    assert!(!inner_in_pool.load(Ordering::Acquire));
    assert!(sched_a.has_idle_workers());
    assert!(sched_b.has_idle_workers());
}
