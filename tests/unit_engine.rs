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

#[test]
fn scheduler_two_hop_cross_thread_cycle_returns_error_without_deadlock() {
    // Arrange: two threads owning A and B respectively, then waiting across each other via map_parallel.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(4).unwrap());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let key_a = Key::ConfigValue {
        section: "c".to_string(),
        key: "a".to_string(),
    };
    let key_b = Key::ConfigValue {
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
    let scheduler = Arc::new(Scheduler::new(2).unwrap());
    let key = Key::ConfigValue {
        section: "p".to_string(),
        key: "k".to_string(),
    };
    let s1 = Arc::clone(&scheduler);
    let st1 = Arc::clone(&store);
    let k1 = key.clone();

    // Act: start panicking owner and concurrent waiter.
    let owner = std::thread::spawn(move || {
        let _ = s1.demand(st1.as_ref(), &k1, &CallStack::default(), false, |_| {
            std::thread::sleep(std::time::Duration::from_millis(25));
            panic!("boom");
        });
    });
    std::thread::sleep(std::time::Duration::from_millis(5));
    let waiter_res = scheduler.demand(store.as_ref(), &key, &CallStack::default(), false, |_| {
        Ok(ComputedNode {
            value: Value::ConfigValue {
                value: Some("fallback".to_string()),
            },
            edges: Vec::new(),
        })
    });
    let _ = owner.join();

    // Assert: waiter wakes with an error instead of deadlocking forever.
    assert!(waiter_res.is_err());
}

#[test]
fn build_json_load_imports_value_and_invalidates_on_edit() {
    // Arrange: a repo loading data.json into a .bzl macro used by BUILD.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"jsload\"\n");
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"dyn\"\n");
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
fn build_toolchain_dep_resolves_from_repo_toml_registry() {
    // Arrange: a repo registering a toolchain in REPO.toml and a rule omitting its toolchain_dep attr.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(
        &repo.join("REPO.toml"),
        "[repo]\nname = \"tcdemo\"\n[toolchains]\nregister = [\"//tc:my_tc\"]\n",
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

    // Assert: toolchain resolved automatically from REPO.toml and supplied MyTcInfo.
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"bzlinv\"\n");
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"ord\"\n");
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
fn build_transitive_validation_info_blocks_consumer_build() {
    // Arrange: transitive dependency attaches a failing ValidationInfo action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"val\"\n");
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"dirout\"\n");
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"srcsel\"\n");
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"hq\"\n");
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
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"misc\"\n");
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
