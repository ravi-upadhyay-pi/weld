use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use super::DefaultRepoResolver;
use super::RepoResolver;
use super::ResolveOptions;
use super::git_fetch::GitCache;
use super::git_fetch::normalize_git_origin;
use super::manifest::DepSpec;
use super::manifest::LockFile;
use super::manifest::LockedRepo;
use super::manifest::format_lock_file;
use super::manifest::parse_lock_file;
use super::manifest::parse_repo_manifest;
use super::toml::parse_toml;
use crate::model::RepoId;

fn run_git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn init_git_repo(dir: &Path, files: &[(&str, &str)]) -> String {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Test User"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    for (rel, content) in files {
        let full = dir.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "init"]);
    run_git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn parse_toml_tables_arrays_escapes_and_comments_succeeds() {
    // Arrange: representative TOML document covering Weld manifest syntax.
    let doc = r#"
# Top comment
[repo]
name = "demo" # inline comment
enabled = true
count = 1_024

[deps]
lib = { git = "https://github.com/org/lib.git", branches = { "pr" = "target", "*" = "*", default = "main" } }
local.path = '../local'

[[items]]
name = "first\nline"
tags = [
    "a",
    'b',
]
"#;

    // Act: parse the document.
    let parsed = parse_toml(doc).unwrap();

    // Assert: nested tables, inline tables, dotted keys, arrays, and escapes decode cleanly.
    assert_eq!(
        parsed["repo"].as_table().unwrap()["name"].as_str(),
        Some("demo")
    );
    assert_eq!(
        parsed["repo"].as_table().unwrap()["count"].as_i64(),
        Some(1024)
    );
    assert_eq!(
        parsed["repo"].as_table().unwrap()["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        parsed["deps"].as_table().unwrap()["local"]
            .as_table()
            .unwrap()["path"]
            .as_str(),
        Some("../local")
    );
    assert_eq!(
        parsed["items"].as_array().unwrap()[0].as_table().unwrap()["name"].as_str(),
        Some("first\nline")
    );
}

#[test]
fn manifest_and_lock_round_trip_preserve_entries() {
    // Arrange: a REPO.toml with branch policy and a REPO.lock with unsorted entries.
    let manifest_text = r#"
[repo]
name = "app"

[deps]
core = { git = "https://github.com/org/core.git", branches = { "pr" = "target", "*" = "*", default = "main" } }

[toolchains]
register = ["//tc:rust"]

[config.rust]
opt_level = 3

[remote_cache]
address = "https://cache.example.com"
upload = true
"#;
    let lock = LockFile {
        repos: vec![
            LockedRepo {
                name: "zeta".to_string(),
                origin: "github.com/org/zeta".to_string(),
                subdir: None,
                rev: "b".repeat(40),
            },
            LockedRepo {
                name: "alpha".to_string(),
                origin: "github.com/org/alpha".to_string(),
                subdir: Some("sub".to_string()),
                rev: "a".repeat(40),
            },
        ],
    };

    // Act: parse manifest and round-trip lock file.
    let manifest = parse_repo_manifest(manifest_text).unwrap();
    let encoded_lock = format_lock_file(&lock);
    let decoded_lock = parse_lock_file(&encoded_lock).unwrap();

    // Assert: manifest sections parse accurately and lock entries are sorted deterministically.
    assert_eq!(manifest.name, "app");
    assert_eq!(manifest.toolchains, vec!["//tc:rust"]);
    assert_eq!(manifest.config["rust"]["opt_level"], "3");
    assert!(manifest.remote_cache.unwrap().tls);
    assert_eq!(decoded_lock.repos[0].name, "alpha");
    assert_eq!(decoded_lock.repos[1].name, "zeta");
}

#[test]
fn normalize_git_origin_unifies_scp_ssh_https_and_file_urls() {
    // Arrange: equivalent URLs across SCP, SSH, HTTPS, trailing slash, and file schemes.
    let urls = [
        "git@github.com:Org/Repo.git",
        "ssh://git@github.com/Org/Repo.git",
        "https://GITHUB.COM/Org/Repo/",
        "https://github.com/Org/Repo.git",
    ];

    // Act: normalize every URL and also a file URL.
    let normalized: Vec<String> = urls.iter().map(|url| normalize_git_origin(url)).collect();
    let file_norm = normalize_git_origin("file:///tmp/demo.git");

    // Assert: all remote forms unify identically and file URL strips scheme and suffix.
    assert!(
        normalized
            .iter()
            .all(|entry| entry == "github.com/Org/Repo")
    );
    assert_eq!(file_norm, "/tmp/demo");
}

#[test]
fn resolve_git_diamond_unifies_shared_origin_and_checks_out_immutably() {
    // Arrange: shared git repo referenced via both `file://` and local path from two deps.
    let tmp = TempDir::new().unwrap();
    let shared_dir = tmp.path().join("shared");
    let shared_rev = init_git_repo(
        &shared_dir,
        &[
            (
                "REPO.toml",
                r#"
[repo]
name = "shared"

[toolchains]
register = ["//tc:shared"]
"#,
            ),
            ("lib.txt", "v1"),
        ],
    );
    let shared_file_url = format!("file://{}", shared_dir.display());
    let dep_a_dir = tmp.path().join("dep_a");
    let dep_a_manifest = format!(
        r#"
[repo]
name = "dep_a"

[deps]
shared = {{ git = "{shared_file_url}", rev = "{shared_rev}" }}

[toolchains]
register = ["//tc:a"]
"#
    );
    init_git_repo(&dep_a_dir, &[("REPO.toml", &dep_a_manifest)]);
    let dep_b_dir = tmp.path().join("dep_b");
    let dep_b_manifest = format!(
        r#"
[repo]
name = "dep_b"

[deps]
shared = {{ git = "{}", rev = "{shared_rev}" }}
"#,
        shared_dir.display()
    );
    init_git_repo(&dep_b_dir, &[("REPO.toml", &dep_b_manifest)]);
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    let root_manifest = format!(
        r#"
[repo]
name = "root"

[deps]
a = {{ path = "{}" }}
b = {{ path = "{}" }}

[toolchains]
register = ["//tc:root"]
"#,
        dep_a_dir.display(),
        dep_b_dir.display()
    );
    fs::write(root_dir.join("REPO.toml"), root_manifest).unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        trusted_branch_fetch: true,
        ..ResolveOptions::default()
    };

    // Act: resolve the diamond repository graph.
    let graph = resolver.resolve(&root_dir, &options).unwrap();
    let shared_from_a = graph
        .resolve_alias(&RepoId::parse("dep_a").unwrap(), "shared")
        .unwrap();
    let shared_from_b = graph
        .resolve_alias(&RepoId::parse("dep_b").unwrap(), "shared")
        .unwrap();
    let checkout_dir = &graph.get(&shared_from_a).unwrap().root_dir;

    // Assert: both edges unify to one RepoId, toolchain order is BFS, and checkout is clean.
    assert_eq!(shared_from_a, shared_from_b);
    assert_eq!(
        fs::read_to_string(checkout_dir.join("lib.txt")).unwrap(),
        "v1"
    );
    assert!(!checkout_dir.join(".git").exists());
    assert_eq!(
        graph.toolchain_order(),
        vec!["//tc:root", "//tc:a", "//tc:shared"]
    );
}

#[test]
fn resolve_workspace_override_and_cycle_detection_work_cleanly() {
    // Arrange: a cyclic pair of local repos plus a separate override workspace.
    let tmp = TempDir::new().unwrap();
    let cyc_a = tmp.path().join("cyc_a");
    let cyc_b = tmp.path().join("cyc_b");
    fs::create_dir_all(&cyc_a).unwrap();
    fs::create_dir_all(&cyc_b).unwrap();
    fs::write(
        cyc_a.join("REPO.toml"),
        format!(
            r#"
[repo]
name = "a"

[deps]
b = {{ path = "{}" }}
"#,
            cyc_b.display()
        ),
    )
    .unwrap();
    fs::write(
        cyc_b.join("REPO.toml"),
        format!(
            r#"
[repo]
name = "b"

[deps]
a = {{ path = "{}" }}
"#,
            cyc_a.display()
        ),
    )
    .unwrap();
    let local_dep = tmp.path().join("local_dep");
    fs::create_dir_all(&local_dep).unwrap();
    fs::write(
        local_dep.join("REPO.toml"),
        r#"
[repo]
name = "local_dep"
"#,
    )
    .unwrap();
    let ws_root = tmp.path().join("ws_root");
    fs::create_dir_all(&ws_root).unwrap();
    fs::write(
        ws_root.join("REPO.toml"),
        r#"
[deps]
lib = { git = "https://example.invalid/unreachable.git", rev = "0000000000000000000000000000000000000000" }
"#,
    )
    .unwrap();
    fs::write(
        ws_root.join("WORKSPACE.toml"),
        format!(
            r#"
[repos]
lib = {{ path = "{}" }}
"#,
            local_dep.display()
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let mut cli_overrides = BTreeMap::new();
    let cli_dep = tmp.path().join("cli_dep");
    fs::create_dir_all(&cli_dep).unwrap();
    fs::write(
        cli_dep.join("REPO.toml"),
        r#"
[repo]
name = "cli_dep"
"#,
    )
    .unwrap();
    cli_overrides.insert("lib".to_string(), cli_dep.clone());

    // Act: trigger cycle error, workspace override, and CLI override precedence.
    let cycle_err = resolver
        .resolve(&cyc_a, &ResolveOptions::default())
        .unwrap_err()
        .to_string();
    let ws_graph = resolver
        .resolve(&ws_root, &ResolveOptions::default())
        .unwrap();
    let cli_graph = resolver
        .resolve(
            &ws_root,
            &ResolveOptions {
                overrides: cli_overrides,
                ..ResolveOptions::default()
            },
        )
        .unwrap();

    // Assert: cycle reported clearly and CLI override beats WORKSPACE.toml which beats remote git.
    assert!(cycle_err.contains("cycle detected"));
    assert_eq!(
        ws_graph.resolve_alias(&RepoId::root(), "lib").unwrap(),
        RepoId::parse("local_dep").unwrap()
    );
    assert_eq!(
        cli_graph.resolve_alias(&RepoId::root(), "lib").unwrap(),
        RepoId::parse("cli_dep").unwrap()
    );
}

#[test]
fn branch_policy_resolve_matches_exact_wildcard_and_default() {
    // Arrange: manifest declaring exact, wildcard, and default branch rules.
    let manifest = parse_repo_manifest(
        r#"
[deps]
core = { git = "https://example.com/core.git", branches = { "pr" = "target", "*" = "*", default = "main" } }
"#,
    )
    .unwrap();
    let DepSpec::Git {
        branches: Some(policy),
        ..
    } = &manifest.deps["core"]
    else {
        panic!("expected git dep with branch policy");
    };

    // Act: resolve exact match, wildcard match, and detached HEAD fallback.
    let exact = policy.resolve(Some("pr")).unwrap();
    let wild = policy.resolve(Some("feature/x")).unwrap();
    let detached = policy.resolve(None).unwrap();

    // Assert: each case selects the intended remote branch.
    assert_eq!(exact, "target");
    assert_eq!(wild, "feature/x");
    assert_eq!(detached, "main");
}
