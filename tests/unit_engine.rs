use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tempfile::TempDir;

use super::Engine;
use super::execute;
use super::loading::MAX_BZL_DEPTH;
use crate::cas::sha256_hex;
use crate::cli::CliArgs;
use crate::cli::Command as CliCommand;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::Stats;
use crate::model::Value;
use crate::store::GraphStore;

fn true_bin() -> &'static str {
    ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("missing standard true binary")
}

fn false_bin() -> &'static str {
    ["/usr/bin/false", "/bin/false"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("missing standard false binary")
}

fn touch_bin() -> &'static str {
    ["/usr/bin/touch", "/bin/touch"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("missing standard touch binary")
}

fn cp_bin() -> &'static str {
    ["/usr/bin/cp", "/bin/cp"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("missing standard cp binary")
}

fn write_repo_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn create_repo(build_contents: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    write_repo_file(&dir.path().join("REPO.toml"), "[repo]\n");
    write_repo_file(&dir.path().join("BUILD"), build_contents);
    dir
}

fn cli_args(repo: &Path, command: CliCommand) -> CliArgs {
    CliArgs {
        json: true,
        repo_override: Some(repo.to_path_buf()),
        stats_json: None,
        command,
    }
}

fn overwrite_source_without_invalidation(
    repo: &Path,
    rel_path: &str,
    new_bytes: &[u8],
    executable: bool,
) {
    let target = repo.join(rel_path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&target, new_bytes).unwrap();
    if executable {
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let canon = repo.canonicalize().unwrap();
    let db_path = repo.join("weld-out/state/graph.db");
    let mut store = GraphStore::open(&db_path, &canon.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    let key = Key::SourceFile {
        path: rel_path.to_string(),
    }
    .encode();
    let mut rec = store.get_node(&key, &mut stats).unwrap().unwrap();
    rec.value = Some(Value::SourceFile(FileObservation::File {
        sha256: sha256_hex(new_bytes),
        executable,
    }));
    store.put_node(rec, None, &mut stats).unwrap();
    store.commit(&mut stats).unwrap();
}

#[test]
fn cmd_test_alias_chain_to_test_rule_resolves_and_reuses_cache() {
    // Arrange: a test_rule behind a two-hop alias chain.
    let tool = true_bin();
    let dir = create_repo(&format!(
        r#"
test_rule(name = "real_test", tool = "{tool}")
alias(name = "hop1", actual = ":real_test")
alias(name = "t_alias", actual = ":hop1")
"#
    ));
    let args = cli_args(
        dir.path(),
        CliCommand::Test {
            targets: vec!["//:t_alias".to_string()],
            case_filter: None,
            rerun: false,
        },
    );

    // Act: run the aliased test twice.
    let first = execute(&args, dir.path()).unwrap();
    let second = execute(&args, dir.path()).unwrap();

    // Assert: both succeed under the requested alias label and the second reuses the cached pass.
    assert!(first.ok, "{:?}", first.error);
    assert_eq!(first.test_reports.len(), 1);
    assert_eq!(first.test_reports[0].label, "//:t_alias");
    assert!(!first.test_reports[0].cases[0].cached);
    assert!(second.ok, "{:?}", second.error);
    assert_eq!(second.test_reports[0].label, "//:t_alias");
    assert!(second.test_reports[0].cases[0].cached);
}

#[test]
fn cmd_test_alias_to_non_test_or_cycle_returns_error() {
    // Arrange: an alias to a non-test export_file and an alias cycle.
    let dir = create_repo(
        r#"
export_file(name = "data", src = "in.txt")
alias(name = "not_a_test", actual = ":data")
alias(name = "cyc_a", actual = ":cyc_b")
alias(name = "cyc_b", actual = ":cyc_a")
"#,
    );
    write_repo_file(&dir.path().join("in.txt"), "hello\n");

    // Act: test both invalid alias targets.
    let non_test = execute(
        &cli_args(
            dir.path(),
            CliCommand::Test {
                targets: vec!["//:not_a_test".to_string()],
                case_filter: None,
                rerun: false,
            },
        ),
        dir.path(),
    )
    .unwrap();
    let cyclic = execute(
        &cli_args(
            dir.path(),
            CliCommand::Test {
                targets: vec!["//:cyc_a".to_string()],
                case_filter: None,
                rerun: false,
            },
        ),
        dir.path(),
    )
    .unwrap();

    // Assert: both fail cleanly with descriptive diagnostics.
    assert!(!non_test.ok);
    assert!(
        non_test
            .error
            .as_deref()
            .unwrap_or("")
            .contains("is not a test target")
    );
    assert!(!cyclic.ok);
    assert!(
        cyclic
            .error
            .as_deref()
            .unwrap_or("")
            .contains("dependency cycle detected")
    );
}

#[test]
fn collect_rule_inputs_relative_tool_stays_out_of_staged_srcs() {
    // Arrange: a repo with one declared source and one separate relative tool.
    let dir = create_repo("");
    write_repo_file(&dir.path().join("a.txt"), "data\n");
    write_repo_file(&dir.path().join("tools/runner"), "tool-bytes\n");
    let (mut engine, _) = Engine::open(Some(dir.path()), dir.path()).unwrap();
    let mut edges = Vec::new();

    // Act: collect inputs with tool outside srcs, then with tool also declared in srcs.
    let (srcs_only, deps_with_tool) = engine
        .collect_rule_inputs(
            &["a.txt".to_string()],
            &[],
            &["tools/runner"],
            "",
            None,
            &mut edges,
        )
        .unwrap();
    let mut dup_edges = Vec::new();
    let (srcs_with_tool, deps_without_dup) = engine
        .collect_rule_inputs(
            &["tools/runner".to_string(), "a.txt".to_string()],
            &[],
            &["tools/runner"],
            "",
            None,
            &mut dup_edges,
        )
        .unwrap();

    // Assert: relative tools stay out of $(SRCS) unless explicitly declared, and never duplicate.
    assert_eq!(srcs_only.len(), 1);
    assert_eq!(srcs_only[0].staged_rel, "in/a.txt");
    assert_eq!(deps_with_tool.len(), 1);
    assert_eq!(deps_with_tool[0].staged_rel, "in/tools/runner");
    assert!(edges.iter().any(|e| e.dep_key.contains("tools/runner")));
    assert_eq!(srcs_with_tool.len(), 2);
    assert!(deps_without_dup.is_empty());
}

#[test]
fn run_changed_digest_cas_eviction_retries_and_avoids_wedge() {
    // Arrange: a runnable export_file built with `true`, then CAS evicted and drifted to `false`.
    let dir = create_repo(
        r#"
export_file(name = "app", src = "app_bin", executable = True)
"#,
    );
    let copied = dir.path().join("app_bin");
    fs::copy(true_bin(), &copied).unwrap();
    fs::set_permissions(&copied, fs::Permissions::from_mode(0o755)).unwrap();
    let run_args = cli_args(
        dir.path(),
        CliCommand::Run {
            target: "//:app".to_string(),
            args: Vec::new(),
        },
    );
    let initial = execute(&run_args, dir.path()).unwrap();
    assert!(initial.ok, "{:?}", initial.error);
    fs::remove_dir_all(dir.path().join("weld-out/out")).unwrap();
    fs::remove_dir_all(dir.path().join("weld-out/state/cas/sha256")).unwrap();
    let false_bytes = fs::read(false_bin()).unwrap();
    overwrite_source_without_invalidation(dir.path(), "app_bin", &false_bytes, true);

    // Act: run after changed-digest CAS eviction, then run a third time to verify no wedge.
    let recovered = execute(&run_args, dir.path()).unwrap();
    let steady = execute(&run_args, dir.path()).unwrap();

    // Assert: recovery runs the genuinely new `false` binary and commits so the next run is steady.
    assert!(!recovered.ok);
    assert_eq!(recovered.run_exit_code, Some(1));
    assert_eq!(recovered.stats.cas_evictions_recovered, 1);
    assert!(!steady.ok);
    assert_eq!(steady.run_exit_code, Some(1));
    assert_eq!(steady.stats.cas_evictions_recovered, 0);
}

#[test]
fn test_changed_digest_cas_eviction_invalidates_stale_pass_and_avoids_wedge() {
    // Arrange: two tests sharing a dependency; warm t1 on v1, evict CAS, then drift output to v2.
    let tool = true_bin();
    let dir = create_repo(&format!(
        r#"
export_file(name = "shared", src = "data.txt")
test_rule(name = "t1", tool = "{tool}", deps = [":shared"])
test_rule(name = "t2", tool = "{tool}", deps = [":shared"])
"#
    ));
    write_repo_file(&dir.path().join("data.txt"), "payload-v1\n");
    let warm = execute(
        &cli_args(
            dir.path(),
            CliCommand::Test {
                targets: vec!["//:t1".to_string()],
                case_filter: None,
                rerun: false,
            },
        ),
        dir.path(),
    )
    .unwrap();
    assert!(warm.ok, "{:?}", warm.error);
    fs::remove_dir_all(dir.path().join("weld-out/state/cas/sha256")).unwrap();
    overwrite_source_without_invalidation(dir.path(), "data.txt", b"payload-v2\n", false);
    let both_args = cli_args(
        dir.path(),
        CliCommand::Test {
            targets: vec!["//:t1".to_string(), "//:t2".to_string()],
            case_filter: None,
            rerun: false,
        },
    );

    // Act: run both tests so t2 triggers changed-digest recovery, then run again.
    let recovered = execute(&both_args, dir.path()).unwrap();
    let steady = execute(&both_args, dir.path()).unwrap();

    // Assert: retry invalidates t1's stale pass, commits updated state, and next run is clean.
    assert!(recovered.ok, "{:?}", recovered.error);
    assert_eq!(recovered.stats.cas_evictions_recovered, 1);
    assert!(!recovered.test_reports[0].cases[0].cached);
    assert!(!recovered.test_reports[1].cases[0].cached);
    assert!(steady.ok, "{:?}", steady.error);
    assert_eq!(steady.stats.cas_evictions_recovered, 0);
    assert!(steady.test_reports[0].cases[0].cached);
    assert!(steady.test_reports[1].cases[0].cached);
}

#[test]
fn build_deep_alias_chain_512_nodes_cold_warm_changed_and_cutoff() {
    // Arrange: a 512-hop alias chain over an export_file on the default test thread stack.
    let depth = 512;
    let mut build = String::from("export_file(name = \"n0\", src = \"in.txt\")\n");
    for i in 1..=depth {
        build.push_str(&format!(
            "alias(name = \"n{i}\", actual = \":n{}\")\n",
            i - 1
        ));
    }
    let dir = create_repo(&build);
    write_repo_file(&dir.path().join("in.txt"), "v1\n");
    let args = cli_args(
        dir.path(),
        CliCommand::Build {
            targets: vec![format!("//:n{depth}")],
        },
    );

    // Act: build cold, build warm, edit leaf source, then add an unrelated neighbor target.
    let cold = execute(&args, dir.path()).unwrap();
    let cold_bytes = fs::read_to_string(&cold.materialized[0]).unwrap();
    let warm = execute(&args, dir.path()).unwrap();
    write_repo_file(&dir.path().join("in.txt"), "v2\n");
    let changed = execute(&args, dir.path()).unwrap();
    let changed_bytes = fs::read_to_string(&changed.materialized[0]).unwrap();
    build.push_str("export_file(name = \"neighbor\", src = \"in.txt\")\n");
    write_repo_file(&dir.path().join("BUILD"), &build);
    let cutoff = execute(&args, dir.path()).unwrap();

    // Assert: all 513 nodes build iteratively, warm skips without descending, edit propagates, neighbor cuts off.
    assert!(cold.ok, "{:?}", cold.error);
    assert_eq!(cold.stats.targets_analyzed, (depth + 1) as u64);
    assert_eq!(cold.stats.targets_skipped_clean, 0);
    assert_eq!(cold_bytes, "v1\n");
    assert!(warm.ok, "{:?}", warm.error);
    assert_eq!(warm.stats.targets_skipped_clean, 1);
    assert_eq!(warm.stats.targets_analyzed, 0);
    assert!(changed.ok, "{:?}", changed.error);
    assert_eq!(changed.stats.targets_analyzed, (depth + 1) as u64);
    assert_eq!(changed_bytes, "v2\n");
    assert!(cutoff.ok, "{:?}", cutoff.error);
    assert_eq!(cutoff.stats.targets_analyzed, 0);
    assert_eq!(cutoff.stats.targets_early_cutoff, (depth + 1) as u64);
}

#[test]
fn build_deep_filegroup_chain_512_nodes_handles_cold_warm_and_change() {
    // Arrange: a 512-hop filegroup chain with a shared leaf export_file.
    let depth = 512;
    let mut build = String::from("export_file(name = \"fg0\", src = \"leaf.txt\")\n");
    for i in 1..=depth {
        build.push_str(&format!(
            "filegroup(name = \"fg{i}\", deps = [\":fg{}\"])\n",
            i - 1
        ));
    }
    let dir = create_repo(&build);
    write_repo_file(&dir.path().join("leaf.txt"), "alpha\n");
    let args = cli_args(
        dir.path(),
        CliCommand::Build {
            targets: vec![format!("//:fg{depth}")],
        },
    );

    // Act: build cold, build warm, then update the leaf and rebuild.
    let cold = execute(&args, dir.path()).unwrap();
    let cold_bytes = fs::read_to_string(&cold.materialized[0]).unwrap();
    let warm = execute(&args, dir.path()).unwrap();
    write_repo_file(&dir.path().join("leaf.txt"), "beta\n");
    let updated = execute(&args, dir.path()).unwrap();
    let updated_bytes = fs::read_to_string(&updated.materialized[0]).unwrap();

    // Assert: iterative evaluation handles 513 nodes cleanly across cold, warm, and edited runs.
    assert!(cold.ok, "{:?}", cold.error);
    assert_eq!(cold.stats.targets_analyzed, (depth + 1) as u64);
    assert_eq!(cold_bytes, "alpha\n");
    assert!(warm.ok, "{:?}", warm.error);
    assert_eq!(warm.stats.targets_skipped_clean, 1);
    assert_eq!(warm.stats.targets_analyzed, 0);
    assert!(updated.ok, "{:?}", updated.error);
    assert_eq!(updated_bytes, "beta\n");
}

#[test]
fn build_suspect_target_does_not_demand_removed_dependency() {
    // Arrange: build `app` depending on `old_dep`, then delete `old_dep` and switch `app` to `new_dep`.
    let dir = create_repo(
        r#"
export_file(name = "old_dep", src = "old.txt")
export_file(name = "new_dep", src = "new.txt")
filegroup(name = "app", deps = [":old_dep"])
"#,
    );
    write_repo_file(&dir.path().join("old.txt"), "old\n");
    write_repo_file(&dir.path().join("new.txt"), "new\n");
    let args = cli_args(
        dir.path(),
        CliCommand::Build {
            targets: vec!["//:app".to_string()],
        },
    );
    let first = execute(&args, dir.path()).unwrap();
    assert!(first.ok, "{:?}", first.error);
    write_repo_file(
        &dir.path().join("BUILD"),
        r#"
export_file(name = "new_dep", src = "new.txt")
filegroup(name = "app", deps = [":new_dep"])
"#,
    );
    fs::remove_file(dir.path().join("old.txt")).unwrap();

    // Act: rebuild `app` while its persisted suspect edges still reference the deleted `old_dep`.
    let rebuilt = execute(&args, dir.path()).unwrap();

    // Assert: loading current TargetDecl first drops stale edges and builds `new_dep` cleanly.
    assert!(rebuilt.ok, "{:?}", rebuilt.error);
    assert_eq!(rebuilt.materialized.len(), 1);
    assert_eq!(
        fs::read_to_string(&rebuilt.materialized[0]).unwrap(),
        "new\n"
    );
}

#[test]
fn build_diamond_dag_and_target_cycle_behave_correctly_iteratively() {
    // Arrange: a diamond DAG sharing `:shared` and a 3-node cycle in the same BUILD file.
    let dir = create_repo(
        r#"
export_file(name = "shared", src = "in.txt")
filegroup(name = "left", deps = [":shared"])
filegroup(name = "right", deps = [":shared"])
filegroup(name = "top", deps = [":left", ":right"])
alias(name = "cyc_a", actual = ":cyc_b")
alias(name = "cyc_b", actual = ":cyc_c")
alias(name = "cyc_c", actual = ":cyc_a")
"#,
    );
    write_repo_file(&dir.path().join("in.txt"), "shared-bytes\n");

    // Act: build the diamond DAG, then attempt to build the cyclic target.
    let dag = execute(
        &cli_args(
            dir.path(),
            CliCommand::Build {
                targets: vec!["//:top".to_string()],
            },
        ),
        dir.path(),
    )
    .unwrap();
    let cycle = execute(
        &cli_args(
            dir.path(),
            CliCommand::Build {
                targets: vec!["//:cyc_a".to_string()],
            },
        ),
        dir.path(),
    )
    .unwrap();

    // Assert: shared dependency is analyzed once and skipped clean on the second branch; cycle errors cleanly.
    assert!(dag.ok, "{:?}", dag.error);
    assert_eq!(dag.materialized.len(), 1);
    assert_eq!(dag.stats.targets_analyzed, 4);
    assert_eq!(dag.stats.targets_skipped_clean, 1);
    assert!(!cycle.ok);
    assert!(
        cycle
            .error
            .as_deref()
            .unwrap_or("")
            .contains("dependency cycle detected"),
        "{:?}",
        cycle.error
    );
}

#[test]
fn cmd_test_deep_alias_chain_512_nodes_resolves_and_runs() {
    // Arrange: a 512-hop alias chain pointing to a test_rule.
    let tool = true_bin();
    let depth = 512;
    let mut build = format!("test_rule(name = \"t0\", tool = \"{tool}\")\n");
    for i in 1..=depth {
        build.push_str(&format!(
            "alias(name = \"t{i}\", actual = \":t{}\")\n",
            i - 1
        ));
    }
    let dir = create_repo(&build);

    // Act: run the test through the 512-hop alias chain.
    let out = execute(
        &cli_args(
            dir.path(),
            CliCommand::Test {
                targets: vec![format!("//:t{depth}")],
                case_filter: None,
                rerun: false,
            },
        ),
        dir.path(),
    )
    .unwrap();

    // Assert: iterative alias resolution reaches `t0` and reports under the requested alias.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.test_reports.len(), 1);
    assert_eq!(out.test_reports[0].label, format!("//:t{depth}"));
    assert!(out.test_reports[0].passed);
}

#[test]
fn bzl_load_cycle_and_depth_limit_guarded_separately() {
    // Arrange: a .bzl cycle and a .bzl chain exceeding MAX_BZL_DEPTH loaded via BUILD and memory warm-up.
    let depth = MAX_BZL_DEPTH + 5;
    let dir = create_repo(&format!(
        "load(\"//:d{depth}.bzl\", \"V\")\nexport_file(name = \"leaf\", src = \"in.txt\")\n"
    ));
    write_repo_file(&dir.path().join("in.txt"), "ok\n");
    write_repo_file(
        &dir.path().join("a.bzl"),
        "load(\"//:b.bzl\", \"B\")\nA = B\n",
    );
    write_repo_file(
        &dir.path().join("b.bzl"),
        "load(\"//:a.bzl\", \"A\")\nB = A\n",
    );
    write_repo_file(&dir.path().join("d0.bzl"), "V = 0\n");
    for i in 1..=depth {
        write_repo_file(
            &dir.path().join(format!("d{i}.bzl")),
            &format!("load(\"//:d{}.bzl\", \"V\")\n", i - 1),
        );
    }

    // Act: trigger BUILD evaluation against the deep .bzl chain, then exercise load_bzl_into_memory directly.
    let build_out = execute(
        &cli_args(
            dir.path(),
            CliCommand::Build {
                targets: vec!["//:leaf".to_string()],
            },
        ),
        dir.path(),
    )
    .unwrap();
    let (mut engine, _) = Engine::open(Some(dir.path()), dir.path()).unwrap();
    let cycle_err = engine.load_bzl_into_memory("a.bzl").unwrap_err();
    let mem_depth_err = engine
        .load_bzl_into_memory(&format!("d{depth}.bzl"))
        .unwrap_err();

    // Assert: .bzl depth and cycle guards fail cleanly without affecting target chain depth.
    assert!(!build_out.ok);
    assert!(
        build_out
            .error
            .as_deref()
            .unwrap_or("")
            .contains("bzl load depth limit"),
        "{:?}",
        build_out.error
    );
    assert!(format!("{cycle_err:#}").contains("dependency cycle detected"));
    assert!(format!("{mem_depth_err:#}").contains("bzl load depth limit"));
}

#[test]
fn cmd_test_subtarget_selection_returns_error() {
    // Arrange: a repository with a normal test_rule.
    let tool = true_bin();
    let dir = create_repo(&format!(r#"test_rule(name = "t", tool = "{tool}")"#));
    let args = cli_args(
        dir.path(),
        CliCommand::Test {
            targets: vec!["//:t[out.txt]".to_string()],
            case_filter: None,
            rerun: false,
        },
    );

    // Act: run `weld test` against a subtarget reference.
    let result = execute(&args, dir.path()).unwrap();

    // Assert: test command rejects subtarget selection cleanly.
    assert!(!result.ok);
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or("")
            .contains("is not a test target"),
        "{:?}",
        result.error
    );
}

#[test]
fn build_deep_subtarget_chain_512_nodes_cuts_off_iteratively() {
    // Arrange: a 512-hop alias chain over a two-output genrule consumed through a subtarget ref.
    let touch = touch_bin();
    let depth = 512;
    let mut build = format!(
        r#"genrule(name = "a0", srcs = ["in.txt"], outs = ["a.txt", "b.txt"], cmd = ["{touch}", "$(OUT a.txt)", "$(OUT b.txt)"])
"#
    );
    for i in 1..=depth {
        build.push_str(&format!(
            "alias(name = \"a{i}\", actual = \":a{}\")\n",
            i - 1
        ));
    }
    build.push_str(&format!(
        "filegroup(name = \"top\", deps = [\":a{depth}[b.txt]\"])\n"
    ));
    let dir = create_repo(&build);
    write_repo_file(&dir.path().join("in.txt"), "v1\n");
    let args = cli_args(
        dir.path(),
        CliCommand::Build {
            targets: vec!["//:top".to_string()],
        },
    );

    // Act: build cold, build warm, then edit the source without changing output bytes.
    let cold = execute(&args, dir.path()).unwrap();
    let warm = execute(&args, dir.path()).unwrap();
    write_repo_file(&dir.path().join("in.txt"), "v2\n");
    let cutoff = execute(&args, dir.path()).unwrap();

    // Assert: deep iterative build succeeds, warm skips clean, and unchanged subtarget cuts off top.
    assert!(cold.ok, "{:?}", cold.error);
    assert_eq!(cold.materialized.len(), 1);
    assert_eq!(cold.stats.actions_executed, 1);
    assert!(warm.ok, "{:?}", warm.error);
    assert_eq!(warm.stats.targets_skipped_clean, 1);
    assert_eq!(warm.stats.nodes_written, 0);
    assert!(cutoff.ok, "{:?}", cutoff.error);
    assert_eq!(cutoff.stats.actions_executed, 1);
    assert_eq!(cutoff.stats.targets_analyzed, 1);
    assert_eq!(cutoff.stats.targets_early_cutoff, (depth + 2) as u64);
}

#[test]
fn build_subtarget_changed_digest_cas_eviction_recovers_and_avoids_wedge() {
    // Arrange: a subtarget consumer built on v1, then CAS evicted while source drifted to v2.
    let cp = cp_bin();
    let dir = create_repo(&format!(
        r#"
genrule(name = "multi", srcs = ["in.txt"], outs = ["a.txt"], cmd = ["{cp}", "$(location in.txt)", "$(OUT a.txt)"])
filegroup(name = "use_a", deps = [":multi[a.txt]"])
"#
    ));
    write_repo_file(&dir.path().join("in.txt"), "v1\n");
    let args = cli_args(
        dir.path(),
        CliCommand::Build {
            targets: vec!["//:use_a".to_string()],
        },
    );
    let initial = execute(&args, dir.path()).unwrap();
    assert!(initial.ok, "{:?}", initial.error);
    fs::remove_dir_all(dir.path().join("weld-out/out")).unwrap();
    fs::remove_dir_all(dir.path().join("weld-out/state/cas/sha256")).unwrap();
    overwrite_source_without_invalidation(dir.path(), "in.txt", b"v2\n", false);

    // Act: rebuild after changed-digest CAS eviction, then rebuild again to verify steady state.
    let recovered = execute(&args, dir.path()).unwrap();
    let steady = execute(&args, dir.path()).unwrap();

    // Assert: recovery propagates through TargetSubtarget to materialize v2 and commits cleanly.
    assert!(recovered.ok, "{:?}", recovered.error);
    assert_eq!(recovered.stats.cas_evictions_recovered, 1);
    assert_eq!(
        fs::read_to_string(&recovered.materialized[0]).unwrap(),
        "v2\n"
    );
    assert!(steady.ok, "{:?}", steady.error);
    assert_eq!(steady.stats.cas_evictions_recovered, 0);
    assert_eq!(steady.stats.nodes_written, 0);
    assert!(!steady.stats.checkpoint_written);
}
