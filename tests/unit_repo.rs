use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use super::DefaultRepoResolver;
use super::RepoResolver;
use super::ResolveOptions;
use super::apply_subdir;
use super::git_fetch::GitCache;
use super::git_fetch::normalize_git_origin;
use super::manifest::DepSpec;
use super::manifest::LockFile;
use super::manifest::LockedRepo;
use super::manifest::format_lock_file;
use super::manifest::parse_lock_file;
use super::manifest::parse_repo_manifest;
use super::toml::TomlValue;
use super::toml::parse_toml;
use crate::model::CanonicalLabel;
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

fn label(raw: &str) -> CanonicalLabel {
    CanonicalLabel::parse(raw, &RepoId::root(), "").unwrap()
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
        parsed["repo"].as_table().unwrap()["count"],
        TomlValue::Int(1024)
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
fn parse_toml_multiline_basic_and_literal_strings_succeed() {
    // Arrange: TOML document with multiline basic (with line-ending escape) and literal strings.
    let doc = "basic = \"\"\"\nhello \\\n   world\"\"\"\nlit = '''\nline1\n\\nline2'''\n";

    // Act: parse the document.
    let parsed = parse_toml(doc).unwrap();

    // Assert: leading newline is trimmed, escapes apply only to basic multiline strings.
    assert_eq!(parsed["basic"].as_str(), Some("hello world"));
    assert_eq!(parsed["lit"].as_str(), Some("line1\n\\nline2"));
}

#[test]
fn parse_toml_duplicate_table_returns_error() {
    // Arrange: TOML document redefining `[repo]`.
    let doc = "[repo]\nname = \"a\"\n[repo]\nname = \"b\"\n";

    // Act: attempt to parse duplicate table headers.
    let result = parse_toml(doc);

    // Assert: duplicate `[table]` definition is rejected.
    assert!(result.is_err());
}

#[test]
fn parse_toml_reopen_array_table_as_table_returns_error() {
    // Arrange: `[[items]]` followed by `[items]`.
    let doc = "[[items]]\nname = \"a\"\n[items]\nname = \"b\"\n";

    // Act: attempt to parse the conflicting header.
    let result = parse_toml(doc);

    // Assert: reopening an array of tables as a plain table is rejected.
    assert!(result.is_err());
}

#[test]
fn parse_toml_append_array_table_to_scalar_array_returns_error() {
    // Arrange: a static array followed by `[[items]]`.
    let doc = "items = [1, 2]\n[[items]]\nname = \"a\"\n";

    // Act: attempt to parse the conflicting array-of-tables header.
    let result = parse_toml(doc);

    // Assert: appending `[[items]]` to a static array is rejected.
    assert!(result.is_err());
}

#[test]
fn parse_toml_mutate_inline_table_returns_error() {
    // Arrange: an inline table mutated by a dotted key afterward.
    let doc = "meta = { a = 1 }\nmeta.b = 2\n";

    // Act: attempt to parse the document.
    let result = parse_toml(doc);

    // Assert: mutating an inline table is rejected.
    assert!(result.is_err());
}

#[test]
fn parse_toml_array_of_tables_allows_repeated_subtable_across_items() {
    // Arrange: two `[[items]]` entries each declaring `[items.meta]`.
    let doc = "[[items]]\n[items.meta]\nk = \"one\"\n[[items]]\n[items.meta]\nk = \"two\"\n";

    // Act: parse the document.
    let parsed = parse_toml(doc).unwrap();

    // Assert: each array element owns its own independent `meta` subtable.
    let items = parsed["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].as_table().unwrap()["meta"].as_table().unwrap()["k"].as_str(),
        Some("one")
    );
    assert_eq!(
        items[1].as_table().unwrap()["meta"].as_table().unwrap()["k"].as_str(),
        Some("two")
    );
}

#[test]
fn parse_toml_duplicate_key_reports_exact_key_line() {
    // Arrange: duplicate key on line 3 followed by a trailing line.
    let doc = "[repo]\nname = \"a\"\nname = \"b\"\n";

    // Act: parse the invalid document.
    let message = parse_toml(doc).unwrap_err().to_string();

    // Assert: error points at line 3 rather than line 4.
    assert!(message.starts_with("line 3:"), "unexpected: {message}");
}

#[test]
fn parse_toml_malformed_ints_return_error() {
    // Arrange: integers with double underscore, trailing underscore, or leading zero.
    let cases = ["x = 1__2\n", "x = 1_\n", "x = _1\n", "x = 0123\n"];

    // Act: attempt to parse each document.
    let results: Vec<_> = cases.into_iter().map(parse_toml).collect();

    // Assert: all malformed integer literals are rejected.
    assert!(results.iter().all(Result::is_err));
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
fn parse_repo_manifest_mistyped_section_returns_error() {
    // Arrange: manifests with mistyped top-level sections.
    let bad_toolchains = "toolchains = [\"//tc:rust\"]\n";
    let bad_repo = "repo = \"app\"\n";

    // Act: parse both invalid manifests.
    let res_a = parse_repo_manifest(bad_toolchains);
    let res_b = parse_repo_manifest(bad_repo);

    // Assert: mistyped sections fail fast instead of defaulting silently.
    assert!(res_a.is_err());
    assert!(res_b.is_err());
}

#[test]
fn parse_repo_manifest_unknown_section_and_dep_field_return_error() {
    // Arrange: manifests with an unknown top-level section and an unknown dep key.
    let bad_section = "[bogus]\nflag = true\n";
    let bad_dep = "[deps]\nlib = { path = \"../lib\", rev = \"abc\" }\n";

    // Act: parse both manifests.
    let res_section = parse_repo_manifest(bad_section);
    let res_dep = parse_repo_manifest(bad_dep);

    // Assert: unknown sections and invalid dep fields are rejected.
    assert!(res_section.is_err());
    assert!(res_dep.is_err());
}

#[test]
fn parse_repo_manifest_branch_policy_wildcard_default_returns_error() {
    // Arrange: branch policy with disallowed `default = "*"`.
    let doc =
        "[deps]\nlib = { git = \"https://example.com/lib.git\", branches = { default = \"*\" } }\n";

    // Act: attempt to parse the manifest.
    let result = parse_repo_manifest(doc);

    // Assert: wildcard default is rejected.
    assert!(result.is_err());
}

#[test]
fn branch_policy_resolve_candidates_exact_has_no_fallback() {
    // Arrange: branch policy with exact, wildcard, and default rules.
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

    // Act: resolve exact, wildcard, and detached HEAD plans.
    let exact = policy.resolve_candidates(Some("pr")).unwrap();
    let wild = policy.resolve_candidates(Some("feature/x")).unwrap();
    let detached = policy.resolve_candidates(None).unwrap();

    // Assert: exact has no fallback while wildcard falls back to default.
    assert_eq!(exact, vec!["target"]);
    assert_eq!(wild, vec!["feature/x", "main"]);
    assert_eq!(detached, vec!["main"]);
}

#[test]
fn normalize_git_origin_unifies_scp_ssh_https_and_drops_ssh_port_22() {
    // Arrange: equivalent URLs across SCP, SSH (with port 22), HTTPS, and trailing slash.
    let urls = [
        "git@github.com:Org/Repo.git",
        "ssh://git@github.com/Org/Repo.git",
        "ssh://git@github.com:22/Org/Repo.git",
        "https://GITHUB.COM/Org/Repo/",
        "https://github.com/Org/Repo.git",
    ];

    // Act: normalize every URL and a percent-encoded file URL.
    let normalized: Vec<String> = urls.iter().map(|url| normalize_git_origin(url)).collect();
    let file_norm = normalize_git_origin("file:///tmp/my%20demo.git");

    // Assert: all remote forms unify identically and file URL percent-decodes cleanly.
    assert!(
        normalized
            .iter()
            .all(|entry| entry == "github.com/Org/Repo")
    );
    assert_eq!(file_norm, "/tmp/my demo");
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

    // Assert: both edges unify to one RepoId, toolchain labels are repo-qualified BFS, checkout clean.
    assert_eq!(shared_from_a, shared_from_b);
    assert_eq!(
        fs::read_to_string(checkout_dir.join("lib.txt")).unwrap(),
        "v1"
    );
    assert!(!checkout_dir.join(".git").exists());
    assert_eq!(
        graph.toolchain_order().unwrap(),
        vec![
            label("//tc:root"),
            label("@dep_a//tc:a"),
            label("@shared//tc:shared")
        ]
    );
}

#[test]
fn resolve_git_branch_wildcard_missing_branch_falls_back_to_default() {
    // Arrange: git repo having only `main`, referenced with wildcard + `default = "main"`.
    let tmp = TempDir::new().unwrap();
    let dep_dir = tmp.path().join("dep");
    let dep_rev = init_git_repo(&dep_dir, &[("hello.txt", "ok")]);
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    fs::write(
        root_dir.join("REPO.toml"),
        format!(
            "[deps]\ndep = {{ git = \"file://{}\", branches = {{ \"*\" = \"*\", default = \"main\" }} }}\n",
            dep_dir.display()
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        trusted_branch_fetch: true,
        current_branch: Some("feature/missing".to_string()),
        ..ResolveOptions::default()
    };

    // Act: resolve against the missing feature branch.
    let graph = resolver.resolve(&root_dir, &options).unwrap();
    let dep_id = graph.resolve_alias(&RepoId::root(), "dep").unwrap();

    // Assert: resolution falls back cleanly to `main`.
    assert_eq!(
        graph.get(&dep_id).unwrap().rev.as_deref(),
        Some(dep_rev.as_str())
    );
}

#[test]
fn resolve_git_branch_network_error_does_not_fall_back_to_default() {
    // Arrange: unreachable git repository with wildcard + `default = "main"`.
    let tmp = TempDir::new().unwrap();
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    fs::write(
        root_dir.join("REPO.toml"),
        format!(
            "[deps]\ndep = {{ git = \"file://{}/does-not-exist\", branches = {{ \"*\" = \"*\", default = \"main\" }} }}\n",
            tmp.path().display()
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        trusted_branch_fetch: true,
        current_branch: Some("feature/x".to_string()),
        ..ResolveOptions::default()
    };

    // Act: resolve against the failing remote.
    let err = resolver
        .resolve(&root_dir, &options)
        .unwrap_err()
        .to_string();

    // Assert: ls-remote failure propagates directly without trying `default`.
    assert!(err.contains("git ls-remote failed"), "unexpected: {err}");
}

#[test]
fn resolve_git_locked_drift_against_pinned_rev_returns_error() {
    // Arrange: REPO.toml pins one commit while REPO.lock locks a different commit.
    let tmp = TempDir::new().unwrap();
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    let pinned = "a".repeat(40);
    let locked = "b".repeat(40);
    fs::write(
        root_dir.join("REPO.toml"),
        format!("[deps]\ndep = {{ git = \"https://example.com/dep.git\", rev = \"{pinned}\" }}\n"),
    )
    .unwrap();
    fs::write(
        root_dir.join("REPO.lock"),
        format_lock_file(&LockFile {
            repos: vec![LockedRepo {
                name: "dep".to_string(),
                origin: "example.com/dep".to_string(),
                subdir: None,
                rev: locked,
            }],
        }),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        locked: true,
        ..ResolveOptions::default()
    };

    // Act: resolve in locked mode.
    let err = resolver
        .resolve(&root_dir, &options)
        .unwrap_err()
        .to_string();

    // Assert: locked drift is rejected explicitly.
    assert!(err.contains("locked revision drift"), "unexpected: {err}");
}

#[test]
fn resolve_git_offline_missing_mirror_returns_error() {
    // Arrange: local git repo not yet mirrored in an empty cache.
    let tmp = TempDir::new().unwrap();
    let dep_dir = tmp.path().join("dep");
    let dep_rev = init_git_repo(&dep_dir, &[("a.txt", "1")]);
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    fs::write(
        root_dir.join("REPO.toml"),
        format!(
            "[deps]\ndep = {{ git = \"file://{}\", rev = \"{dep_rev}\" }}\n",
            dep_dir.display()
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        offline: true,
        ..ResolveOptions::default()
    };

    // Act: attempt resolution in offline mode.
    let err = resolver
        .resolve(&root_dir, &options)
        .unwrap_err()
        .to_string();

    // Assert: offline mode refuses to clone.
    assert!(err.contains("offline mode"), "unexpected: {err}");
}

#[test]
fn resolve_nested_same_named_repos_allocate_distinct_ids() {
    // Arrange: root depends on `outer` (named `dup`), which depends on `inner` (also named `dup`).
    let tmp = TempDir::new().unwrap();
    let inner = tmp.path().join("inner");
    let outer = tmp.path().join("outer");
    let root = tmp.path().join("root");
    fs::create_dir_all(&inner).unwrap();
    fs::create_dir_all(&outer).unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::write(inner.join("REPO.toml"), "[repo]\nname = \"dup\"\n").unwrap();
    fs::write(
        outer.join("REPO.toml"),
        format!(
            "[repo]\nname = \"dup\"\n[deps]\ninner = {{ path = \"{}\" }}\n",
            inner.display()
        ),
    )
    .unwrap();
    fs::write(
        root.join("REPO.toml"),
        format!("[deps]\nouter = {{ path = \"{}\" }}\n", outer.display()),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));

    // Act: resolve the nested graph.
    let graph = resolver.resolve(&root, &ResolveOptions::default()).unwrap();
    let outer_id = graph.resolve_alias(&RepoId::root(), "outer").unwrap();
    let inner_id = graph.resolve_alias(&outer_id, "inner").unwrap();

    // Assert: both repositories stay distinct without overwriting one another.
    assert_ne!(outer_id, inner_id);
    assert_eq!(graph.repos.len(), 3);
}

#[test]
#[cfg(unix)]
fn apply_subdir_symlink_escape_returns_error() {
    // Arrange: repo root containing a symlink pointing outside.
    let tmp = TempDir::new().unwrap();
    let base = tmp.path().join("repo");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, base.join("escape")).unwrap();

    // Act: attempt to resolve subdir through the symlink.
    let result = apply_subdir(&base, Some("escape"));

    // Assert: symlink subdir escape is rejected.
    assert!(result.is_err());
}

#[test]
fn resolve_remote_git_path_dep_escape_returns_error() {
    // Arrange: remote git repo declaring a relative path dep escaping its checkout root.
    let tmp = TempDir::new().unwrap();
    let remote = tmp.path().join("remote");
    let rev = init_git_repo(
        &remote,
        &[(
            "REPO.toml",
            "[repo]\nname = \"remote\"\n[deps]\nevil = { path = \"../outside\" }\n",
        )],
    );
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("REPO.toml"),
        format!(
            "[deps]\nremote = {{ git = \"file://{}\", rev = \"{rev}\" }}\n",
            remote.display()
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));

    // Act: attempt to resolve the remote repo graph.
    let err = resolver
        .resolve(&root, &ResolveOptions::default())
        .unwrap_err()
        .to_string();

    // Assert: escaping path dependency from a remote repo is rejected.
    assert!(err.contains("escapes checkout root"), "unexpected: {err}");
}

#[test]
fn resolve_root_override_unifies_transitive_git_dep() {
    // Arrange: root overrides an unreachable git dep with a local dir; mid repo also depends on that git URL.
    let tmp = TempDir::new().unwrap();
    let local_lib = tmp.path().join("local_lib");
    fs::create_dir_all(&local_lib).unwrap();
    fs::write(
        local_lib.join("REPO.toml"),
        "[repo]\nname = \"local_lib\"\n",
    )
    .unwrap();
    let mid = tmp.path().join("mid");
    fs::create_dir_all(&mid).unwrap();
    let unreachable = "https://example.invalid/unreachable.git";
    fs::write(
        mid.join("REPO.toml"),
        format!(
            "[repo]\nname = \"mid\"\n[deps]\nlib = {{ git = \"{unreachable}\", rev = \"{}\" }}\n",
            "0".repeat(40)
        ),
    )
    .unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("REPO.toml"),
        format!(
            "[deps]\nlib = {{ git = \"{unreachable}\", rev = \"{}\" }}\nmid = {{ path = \"{}\" }}\n",
            "0".repeat(40),
            mid.display()
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        overrides: BTreeMap::from([("lib".to_string(), local_lib)]),
        ..ResolveOptions::default()
    };

    // Act: resolve the graph with the root CLI override.
    let graph = resolver.resolve(&root, &options).unwrap();
    let from_root = graph.resolve_alias(&RepoId::root(), "lib").unwrap();
    let from_mid = graph
        .resolve_alias(&RepoId::parse("mid").unwrap(), "lib")
        .unwrap();

    // Assert: transitive git reference unifies with root's local override without hitting the network.
    assert_eq!(from_root, RepoId::parse("local_lib").unwrap());
    assert_eq!(from_mid, from_root);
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
            "[repo]\nname = \"a\"\n[deps]\nb = {{ path = \"{}\" }}\n",
            cyc_b.display()
        ),
    )
    .unwrap();
    fs::write(
        cyc_b.join("REPO.toml"),
        format!(
            "[repo]\nname = \"b\"\n[deps]\na = {{ path = \"{}\" }}\n",
            cyc_a.display()
        ),
    )
    .unwrap();
    let local_dep = tmp.path().join("local_dep");
    fs::create_dir_all(&local_dep).unwrap();
    fs::write(
        local_dep.join("REPO.toml"),
        "[repo]\nname = \"local_dep\"\n",
    )
    .unwrap();
    let ws_root = tmp.path().join("ws_root");
    fs::create_dir_all(&ws_root).unwrap();
    fs::write(
        ws_root.join("REPO.toml"),
        format!(
            "[deps]\nlib = {{ git = \"https://example.invalid/unreachable.git\", rev = \"{}\" }}\n",
            "0".repeat(40)
        ),
    )
    .unwrap();
    fs::write(
        ws_root.join("WORKSPACE.toml"),
        format!("[repos]\nlib = {{ path = \"{}\" }}\n", local_dep.display()),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let cli_dep = tmp.path().join("cli_dep");
    fs::create_dir_all(&cli_dep).unwrap();
    fs::write(cli_dep.join("REPO.toml"), "[repo]\nname = \"cli_dep\"\n").unwrap();
    let cli_overrides = BTreeMap::from([("lib".to_string(), cli_dep)]);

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
fn resolve_local_config_overrides_remote_cache_and_layers_config_sections() {
    // Arrange: REPO.toml defines base remote_cache and config; .weld.local.toml overrides both.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("app");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("REPO.toml"),
        r#"[repo]
name = "app"

[remote_cache]
address = "old.invalid:8980"
upload = false
tls = true

[config.build]
profile = "debug"
jobs = "2"
"#,
    )
    .unwrap();
    fs::write(
        root.join(".weld.local.toml"),
        r#"[remote_cache]
address = "127.0.0.1:9999"
upload = true
tls = false

[config.build]
profile = "release"

[config.extra]
flag = "on"
"#,
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));

    // Act: resolve the repository graph.
    let graph = resolver.resolve(&root, &ResolveOptions::default()).unwrap();

    // Assert: remote_cache is overridden and config keys merge over REPO.toml defaults.
    let manifest = &graph.get(&RepoId::root()).unwrap().manifest;
    let remote = manifest.remote_cache.as_ref().unwrap();
    assert_eq!(remote.address, "127.0.0.1:9999");
    assert!(remote.upload);
    assert!(!remote.tls);
    assert_eq!(manifest.config["build"]["profile"], "release");
    assert_eq!(manifest.config["build"]["jobs"], "2");
    assert_eq!(manifest.config["extra"]["flag"], "on");
}
