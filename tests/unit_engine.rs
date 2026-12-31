use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tempfile::TempDir;

use super::Engine;
use super::execute;
use super::graph::MAX_DEMAND_DEPTH;
use crate::cas::sha256_hex;
use crate::cli::CliArgs;
use crate::cli::Command as CliCommand;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::Stats;
use crate::model::Value;
use crate::store::GraphStore;

fn false_bin() -> &'static str {
    ["/usr/bin/false", "/bin/false"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("missing standard false binary")
}

fn true_bin() -> &'static str {
    ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .expect("missing standard true binary")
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
fn build_deep_dependency_chain_returns_depth_limit_error() {
    // Arrange: an alias chain deeper than MAX_DEMAND_DEPTH.
    let depth = MAX_DEMAND_DEPTH + 10;
    let mut build = String::from("export_file(name = \"n0\", src = \"in.txt\")\n");
    for i in 1..=depth {
        build.push_str(&format!(
            "alias(name = \"n{i}\", actual = \":n{}\")\n",
            i - 1
        ));
    }
    let dir = create_repo(&build);
    write_repo_file(&dir.path().join("in.txt"), "leaf\n");

    // Act: demand the top of the chain.
    let out = execute(
        &cli_args(
            dir.path(),
            CliCommand::Build {
                targets: vec![format!("//:n{depth}")],
            },
        ),
        dir.path(),
    )
    .unwrap();

    // Assert: returns a bounded depth diagnostic instead of overflowing the stack.
    assert!(!out.ok);
    assert!(
        out.error
            .as_deref()
            .unwrap_or("")
            .contains("dependency depth limit"),
        "{:?}",
        out.error
    );
}

#[test]
fn build_deep_genrule_chain_returns_depth_limit_error() {
    // Arrange: a genrule dependency chain deeper than MAX_DEMAND_DEPTH.
    let tool = true_bin();
    let depth = MAX_DEMAND_DEPTH + 10;
    let mut build = String::from("export_file(name = \"g0\", src = \"in.txt\")\n");
    for i in 1..=depth {
        build.push_str(&format!(
            "genrule(name = \"g{i}\", deps = [\":g{}\"], outs = [\"o{i}\"], cmd = [\"{tool}\"])\n",
            i - 1
        ));
    }
    let dir = create_repo(&build);
    write_repo_file(&dir.path().join("in.txt"), "leaf\n");

    // Act: demand the top of the genrule chain.
    let out = execute(
        &cli_args(
            dir.path(),
            CliCommand::Build {
                targets: vec![format!("//:g{depth}")],
            },
        ),
        dir.path(),
    )
    .unwrap();

    // Assert: returns a bounded depth diagnostic instead of overflowing the stack.
    assert!(!out.ok);
    assert!(
        out.error
            .as_deref()
            .unwrap_or("")
            .contains("dependency depth limit"),
        "{:?}",
        out.error
    );
}

#[test]
fn load_bzl_into_memory_cycle_and_depth_limit_return_errors() {
    // Arrange: a two-file .bzl cycle and a deep .bzl chain exceeding MAX_DEMAND_DEPTH.
    let dir = create_repo("");
    write_repo_file(
        &dir.path().join("a.bzl"),
        "load(\"//:b.bzl\", \"B\")\nA = B\n",
    );
    write_repo_file(
        &dir.path().join("b.bzl"),
        "load(\"//:a.bzl\", \"A\")\nB = A\n",
    );
    let depth = MAX_DEMAND_DEPTH + 5;
    write_repo_file(&dir.path().join("d0.bzl"), "V = 0\n");
    for i in 1..=depth {
        write_repo_file(
            &dir.path().join(format!("d{i}.bzl")),
            &format!("load(\"//:d{}.bzl\", \"V\")\n", i - 1),
        );
    }
    let (mut engine, _) = Engine::open(Some(dir.path()), dir.path()).unwrap();

    // Act: load the cycle and the deep chain directly into memory.
    let cycle_err = engine.load_bzl_into_memory("a.bzl").unwrap_err();
    let depth_err = engine
        .load_bzl_into_memory(&format!("d{depth}.bzl"))
        .unwrap_err();

    // Assert: both fail cleanly without runaway recursion.
    assert!(format!("{cycle_err:#}").contains("dependency cycle detected"));
    assert!(format!("{depth_err:#}").contains("dependency depth limit"));
}
