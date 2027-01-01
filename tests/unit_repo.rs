use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;
use url::Url;

use super::DefaultRepoResolver;
use super::RefreshDeps;
use super::RepoGraph;
use super::RepoResolver;
use super::ResolveOptions;
use super::find_repo_root;
use super::find_workspace_manifest;
use super::git_fetch::GitCache;
use super::git_fetch::normalize_git_origin;
use super::inspect_workspace;
use super::load_effective_install_config;
use super::load_effective_ui_mode;
use super::manifest::DepSpec;
use super::manifest::LOCK_FILE_NAME;
use super::manifest::LOCK_VERSION;
use super::manifest::LockFile;
use super::manifest::LockedRepo;
use super::manifest::format_lock_file;
use super::manifest::parse_local_config;
use super::manifest::parse_lock_file;
use super::manifest::parse_manifest;
use super::manifest::parse_repo_manifest;
use super::manifest::parse_user_config;
use super::manifest::parse_workspace_manifest;
use super::manifest::user_config_path_from;
use super::resolve::apply_subdir;
use crate::changes::WatcherMode;
use crate::fs_util::canonicalize_clean;
use crate::model::CanonicalLabel;
use crate::model::RepoId;
use crate::model::SandboxMode;
use crate::model::StorageConfig;
use crate::model::UiMode;
use crate::store::PersistencePolicy;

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
fn manifest_and_lock_round_trip_preserve_entries() {
    // Arrange: a WELD manifest with branch policy and a WELD.lock with unsorted entries.
    let manifest_text = r#"
repo(
    name = "app",
    toolchains = ["//tc:rust"],
    config = {"rust": {"opt_level": 3}},
    remote_cache = cache("https://cache.example.com", upload = True),
)
git_dep(
    name = "core",
    url = "https://github.com/org/core.git",
    branches = {"pr": "target", "*": "*", "default": "main"},
)
local_dep(name = "helper", path = "../helper", subdir = "sub")
"#;
    let lock = LockFile {
        version: LOCK_VERSION,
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

    // Act: parse manifest and round-trip JSON lock file.
    let manifest = parse_repo_manifest(manifest_text).unwrap();
    let encoded_lock = format_lock_file(&lock);
    let decoded_lock = parse_lock_file(&encoded_lock).unwrap();

    // Assert: manifest sections parse accurately and lock entries are sorted JSON with version 1.
    assert_eq!(manifest.name, "app");
    assert_eq!(manifest.toolchains, vec!["//tc:rust"]);
    assert_eq!(manifest.config["rust"]["opt_level"], "3");
    assert!(manifest.remote_cache.unwrap().tls);
    assert_eq!(decoded_lock.version, 1);
    assert_eq!(decoded_lock.repos[0].name, "alpha");
    assert_eq!(decoded_lock.repos[1].name, "zeta");
    assert!(encoded_lock.trim_start().starts_with('{'));
}

#[test]
fn parse_repo_manifest_rejects_duplicate_repo_duplicate_dep_and_conflicting_selectors() {
    // Arrange: invalid WELD snippets exercising strict declarative invariants.
    let double_repo = "repo(name = \"a\")\nrepo(name = \"b\")\n";
    let dup_dep = "local_dep(\"x\", \"../a\")\ngit_dep(\"x\", \"https://example.com/x.git\")\n";
    let rev_and_branch =
        "git_dep(\"x\", \"https://example.com/x.git\", rev = \"abc\", branch = \"main\")\n";
    let branch_and_branches = "git_dep(\"x\", \"https://example.com/x.git\", branch = \"main\", branches = {\"default\": \"main\"})\n";
    let rev_and_branches = "git_dep(\"x\", \"https://example.com/x.git\", rev = \"abc\", branches = {\"default\": \"main\"})\n";

    // Act: attempt to parse each invalid manifest.
    let results = [
        parse_repo_manifest(double_repo),
        parse_repo_manifest(dup_dep),
        parse_repo_manifest(rev_and_branch),
        parse_repo_manifest(branch_and_branches),
        parse_repo_manifest(rev_and_branches),
    ];

    // Assert: every invalid declaration is rejected.
    assert!(results.iter().all(Result::is_err));
}

#[test]
fn parse_workspace_manifest_supports_workspace_dict_and_flat_local_repo() {
    // Arrange: WELD combining workspace(members, repos) and flat local_repo() calls.
    let doc = r#"
workspace(
    members = ["app", "lib"],
    repos = {
        "a": "../a",
        "b": {"path": "../b", "subdir": "pkg"},
    },
)
local_repo("c", "../c", subdir = "sub")
"#;

    // Act: parse the workspace manifest.
    let ws = parse_workspace_manifest(doc).unwrap();

    // Assert: members and all repo override forms parse cleanly.
    assert_eq!(ws.members, vec!["app", "lib"]);
    assert_eq!(ws.repos["a"].path, "../a");
    assert_eq!(ws.repos["a"].subdir, None);
    assert_eq!(ws.repos["b"].path, "../b");
    assert_eq!(ws.repos["b"].subdir.as_deref(), Some("pkg"));
    assert_eq!(ws.repos["c"].path, "../c");
    assert_eq!(ws.repos["c"].subdir.as_deref(), Some("sub"));
}

#[test]
fn parse_local_config_parses_repos_remote_cache_and_config_kwargs() {
    // Arrange: .weld.local using local_repo, remote_cache, and config(**kwargs).
    let doc = r#"
local_repo("core", "../core-local")
cache("127.0.0.1:9090", upload = True, tls = False)
config(build = {"profile": "release", "jobs": 4}, extra = {"flag": True})
"#;

    // Act: parse local configuration.
    let cfg = parse_local_config(doc).unwrap();

    // Assert: local overrides, cache settings, and config sections decode cleanly.
    assert_eq!(cfg.repos["core"].path, "../core-local");
    let cache = cfg.remote_cache.unwrap();
    assert_eq!(cache.address, "127.0.0.1:9090");
    assert!(cache.upload);
    assert!(!cache.tls);
    assert_eq!(cfg.config["build"]["profile"], "release");
    assert_eq!(cfg.config["build"]["jobs"], "4");
    assert_eq!(cfg.config["extra"]["flag"], "true");
}

#[test]
fn parse_lock_file_rejects_wrong_version_and_unknown_fields() {
    // Arrange: lock JSON with unsupported version and an unexpected extra field.
    let bad_version = r#"{"version": 2, "repos": []}"#;
    let bad_field = r#"{"version": 1, "repos": [], "extra": true}"#;

    // Act: attempt to parse both lock files.
    let res_version = parse_lock_file(bad_version);
    let res_field = parse_lock_file(bad_field);

    // Assert: version mismatch and unknown fields fail strictly.
    assert!(res_version.is_err());
    assert!(res_field.is_err());
}

#[test]
fn parse_repo_manifest_mistyped_section_returns_error() {
    // Arrange: manifests with mistyped argument types or unknown globals.
    let bad_toolchains = "repo(toolchains = \"//tc:rust\")\n";
    let bad_global = "bogus(flag = True)\n";

    // Act: parse both invalid manifests.
    let res_a = parse_repo_manifest(bad_toolchains);
    let res_b = parse_repo_manifest(bad_global);

    // Assert: mistyped fields and unknown globals fail fast.
    assert!(res_a.is_err());
    assert!(res_b.is_err());
}

#[test]
fn parse_repo_manifest_branch_policy_wildcard_default_returns_error() {
    // Arrange: branch policy with disallowed `"default": "*"`.
    let doc =
        "git_dep(\"lib\", \"https://example.com/lib.git\", branches = {\"default\": \"*\"})\n";

    // Act: attempt to parse the manifest.
    let result = parse_repo_manifest(doc);

    // Assert: wildcard default is rejected.
    assert!(result.is_err());
}

#[test]
fn branch_policy_resolve_candidates_exact_has_no_fallback() {
    // Arrange: branch policy with exact, wildcard, and default rules.
    let manifest = parse_repo_manifest(
        "git_dep(\"core\", \"https://example.com/core.git\", branches = {\"pr\": \"target\", \"*\": \"*\", \"default\": \"main\"})\n",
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

fn starlark_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn file_url(path: &Path) -> String {
    Url::from_directory_path(path)
        .expect("directory path URL")
        .to_string()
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
                "WELD",
                "repo(name = \"shared\", toolchains = [\"//tc:shared\"])\n",
            ),
            ("lib.txt", "v1"),
        ],
    );
    let shared_file_url = file_url(&shared_dir);
    let dep_a_dir = tmp.path().join("dep_a");
    let dep_a_manifest = format!(
        "repo(name = \"dep_a\", toolchains = [\"//tc:a\"])\ngit_dep(\"shared\", \"{shared_file_url}\", rev = \"{shared_rev}\")\n"
    );
    init_git_repo(&dep_a_dir, &[("WELD", &dep_a_manifest)]);
    let dep_b_dir = tmp.path().join("dep_b");
    let dep_b_manifest = format!(
        "repo(name = \"dep_b\")\ngit_dep(\"shared\", \"{}\", rev = \"{shared_rev}\")\n",
        starlark_path(&shared_dir)
    );
    init_git_repo(&dep_b_dir, &[("WELD", &dep_b_manifest)]);
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    let root_manifest = format!(
        "repo(name = \"root\", toolchains = [\"//tc:root\"])\nlocal_dep(\"a\", \"{}\")\nlocal_dep(\"b\", \"{}\")\n",
        starlark_path(&dep_a_dir),
        starlark_path(&dep_b_dir)
    );
    fs::write(root_dir.join("WELD"), root_manifest).unwrap();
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
        root_dir.join("WELD"),
        format!(
            "git_dep(\"dep\", \"{}\", branches = {{\"*\": \"*\", \"default\": \"main\"}})\n",
            file_url(&dep_dir)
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
        root_dir.join("WELD"),
        format!(
            "git_dep(\"dep\", \"{}\", branches = {{\"*\": \"*\", \"default\": \"main\"}})\n",
            file_url(&tmp.path().join("does-not-exist"))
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
    // Arrange: WELD pins one commit while WELD.lock locks a different commit.
    let tmp = TempDir::new().unwrap();
    let root_dir = tmp.path().join("root");
    fs::create_dir_all(&root_dir).unwrap();
    let pinned = "a".repeat(40);
    let locked = "b".repeat(40);
    fs::write(
        root_dir.join("WELD"),
        format!("git_dep(\"dep\", \"https://example.com/dep.git\", rev = \"{pinned}\")\n"),
    )
    .unwrap();
    fs::write(
        root_dir.join("WELD.lock"),
        format_lock_file(&LockFile {
            version: LOCK_VERSION,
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
        root_dir.join("WELD"),
        format!(
            "git_dep(\"dep\", \"{}\", rev = \"{dep_rev}\")\n",
            file_url(&dep_dir)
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
    fs::write(inner.join("WELD"), "repo(name = \"dup\")\n").unwrap();
    fs::write(
        outer.join("WELD"),
        format!(
            "repo(name = \"dup\")\nlocal_dep(\"inner\", \"{}\")\n",
            starlark_path(&inner)
        ),
    )
    .unwrap();
    fs::write(
        root.join("WELD"),
        format!("local_dep(\"outer\", \"{}\")\n", starlark_path(&outer)),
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
            "WELD",
            "repo(name = \"remote\")\nlocal_dep(\"evil\", \"../outside\")\n",
        )],
    );
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        format!(
            "git_dep(\"remote\", \"{}\", rev = \"{rev}\")\n",
            file_url(&remote)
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
    fs::write(local_lib.join("WELD"), "repo(name = \"local_lib\")\n").unwrap();
    let mid = tmp.path().join("mid");
    fs::create_dir_all(&mid).unwrap();
    let unreachable = "https://example.invalid/unreachable.git";
    fs::write(
        mid.join("WELD"),
        format!(
            "repo(name = \"mid\")\ngit_dep(\"lib\", \"{unreachable}\", rev = \"{}\")\n",
            "0".repeat(40)
        ),
    )
    .unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        format!(
            "local_dep(\"app\", \"{}\")\ngit_dep(\"lib\", \"{unreachable}\", rev = \"{}\")\n",
            starlark_path(&mid),
            "0".repeat(40),
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        overrides: BTreeMap::from([("lib".to_string(), local_lib)]),
        ..ResolveOptions::default()
    };

    // Act: resolve the graph where alphabetical key "app" precedes overridden "lib".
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
        cyc_a.join("WELD"),
        format!(
            "repo(name = \"a\")\nlocal_dep(\"b\", \"{}\")\n",
            starlark_path(&cyc_b)
        ),
    )
    .unwrap();
    fs::write(
        cyc_b.join("WELD"),
        format!(
            "repo(name = \"b\")\nlocal_dep(\"a\", \"{}\")\n",
            starlark_path(&cyc_a)
        ),
    )
    .unwrap();
    let local_dep = tmp.path().join("local_dep");
    fs::create_dir_all(&local_dep).unwrap();
    fs::write(local_dep.join("WELD"), "repo(name = \"local_dep\")\n").unwrap();
    let ws_parent = tmp.path().join("ws");
    let ws_root = ws_parent.join("app");
    fs::create_dir_all(&ws_root).unwrap();
    fs::write(
        ws_root.join("WELD"),
        format!(
            "git_dep(\"lib\", \"https://example.invalid/unreachable.git\", rev = \"{}\")\n",
            "0".repeat(40)
        ),
    )
    .unwrap();
    fs::write(
        ws_parent.join("WELD"),
        format!("local_repo(\"lib\", \"{}\")\n", starlark_path(&local_dep)),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let cli_dep = tmp.path().join("cli_dep");
    fs::create_dir_all(&cli_dep).unwrap();
    fs::write(cli_dep.join("WELD"), "repo(name = \"cli_dep\")\n").unwrap();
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

    // Assert: cycle reported clearly and CLI override beats WELD which beats remote git.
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
    // Arrange: WELD defines base remote_cache and config; .weld.local overrides both.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("app");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        r#"repo(
    name = "app",
    remote_cache = cache("old.invalid:8980", upload = False, tls = True),
    config = {"build": {"profile": "debug", "jobs": "2"}},
)
"#,
    )
    .unwrap();
    fs::write(
        root.join(".weld.local"),
        r#"cache("127.0.0.1:9999", upload = True, tls = False)
config(build = {"profile": "release"}, extra = {"flag": "on"})
"#,
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));

    // Act: resolve the repository graph.
    let graph = resolver.resolve(&root, &ResolveOptions::default()).unwrap();

    // Assert: remote_cache is overridden and config keys merge over WELD defaults.
    let manifest = &graph.get(&RepoId::root()).unwrap().manifest;
    let remote = manifest.remote_cache.as_ref().unwrap();
    assert_eq!(remote.address, "127.0.0.1:9999");
    assert!(remote.upload);
    assert!(!remote.tls);
    assert_eq!(manifest.config["build"]["profile"], "release");
    assert_eq!(manifest.config["build"]["jobs"], "2");
    assert_eq!(manifest.config["extra"]["flag"], "on");
}

#[test]
fn user_config_precedence_cli_beats_local_beats_user_beats_manifest() {
    // Arrange: WELD, config.weld, .weld.local, and CLI override layering partial storage fields.
    let tmp = TempDir::new().unwrap();
    let base = canonicalize_clean(tmp.path()).unwrap();
    let root = base.join("app");
    let user_cfg_path = base.join("config.weld");
    let cli_dep = base.join("cli_dep");
    let local_dep = base.join("local_dep");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&cli_dep).unwrap();
    fs::create_dir_all(&local_dep).unwrap();
    fs::write(cli_dep.join("WELD"), r#"repo(name = "cli_dep")"#).unwrap();
    fs::write(local_dep.join("WELD"), r#"repo(name = "local_dep")"#).unwrap();
    fs::write(
        root.join("WELD"),
        r#"repo(name = "app", config = {"build": {"mode": "base", "keep": "1"}})
git_dep("dep", "https://example.invalid/dep.git", rev = "0000000000000000000000000000000000000000")
persistence("always")
watcher("vcs")
storage(stale_cas_days = 30, prune_cas_on_graph_prune = False, daemon_max_nodes = 1000)
sandbox("auto")
build(materialize = True)
ui("interactive")
"#,
    )
    .unwrap();
    fs::write(
        &user_cfg_path,
        r#"persistence("on_success")
watcher("os")
storage(stale_cas_days = 7, daemon_max_nodes = 2000)
sandbox("off")
build(materialize = False)
ui("ci")
cache("127.0.0.1:7777", upload = False, tls = False)
config(build = {"mode": "user"}, user_only = {"a": "1"})
"#,
    )
    .unwrap();
    fs::write(
        root.join(".weld.local"),
        format!(
            r#"local_repo("dep", "{}")
storage(daemon_max_nodes = 500)
ui("agent")
cache("127.0.0.1:8888", upload = True, tls = False)
config(build = {{"mode": "local"}})
"#,
            starlark_path(&local_dep)
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        overrides: BTreeMap::from([("dep".to_string(), cli_dep)]),
        user_config_path: Some(user_cfg_path.clone()),
        ..ResolveOptions::default()
    };

    // Act: resolve tracked graph and inspect effective UI mode with and without repo root.
    let (graph, stamped) = resolver.resolve_tracked(&root, &options).unwrap();
    let repo_ui = load_effective_ui_mode(Some(&root), Some(&user_cfg_path)).unwrap();
    let user_only_ui = load_effective_ui_mode(None, Some(&user_cfg_path)).unwrap();

    // Assert: CLI beats .weld.local beats config.weld beats WELD and partial storage merges cleanly.
    let manifest = &graph.get(&RepoId::root()).unwrap().manifest;
    assert_eq!(
        graph.resolve_alias(&RepoId::root(), "dep").unwrap(),
        RepoId::parse("cli_dep").unwrap()
    );
    assert_eq!(manifest.persistence, Some(PersistencePolicy::OnSuccess));
    assert_eq!(manifest.watcher, Some(WatcherMode::Os));
    assert_eq!(
        manifest.storage,
        StorageConfig {
            stale_cas_days: Some(7),
            prune_cas_on_graph_prune: Some(false),
            daemon_max_nodes: Some(500),
            cas_retention: None,
        }
    );
    assert_eq!(manifest.sandbox, Some(SandboxMode::Off));
    assert_eq!(manifest.build_materialize, Some(false));
    assert_eq!(manifest.ui, Some(UiMode::Agent));
    assert_eq!(
        manifest.remote_cache.as_ref().unwrap().address,
        "127.0.0.1:8888"
    );
    assert_eq!(manifest.config["build"]["mode"], "local");
    assert_eq!(manifest.config["build"]["keep"], "1");
    assert_eq!(manifest.config["user_only"]["a"], "1");
    assert_eq!(repo_ui, Some(UiMode::Agent));
    assert_eq!(user_only_ui, Some(UiMode::Ci));
    assert!(stamped.iter().any(|(path, _)| path == &user_cfg_path));
    assert!(
        stamped
            .iter()
            .any(|(path, _)| path == &root.join(".weld.local"))
    );
}

#[test]
fn storage_config_resolve_defaults_prune_cas_on_graph_prune_to_false() {
    // Arrange: default empty storage config.
    let cfg = StorageConfig::default();

    // Act: resolve defaults.
    let resolved = cfg.resolve();

    // Assert: prune_cas_on_graph_prune defaults to false (opt-in).
    assert!(!resolved.prune_cas_on_graph_prune);
}

#[test]
fn user_config_local_repo_rejected_in_config_weld() {
    // Arrange: config.weld snippets containing disallowed local_repo() and negative storage value.
    let bad_local_repo = r#"local_repo("dep", "../dep")"#;
    let bad_storage = r#"storage(stale_cas_days = -1)"#;

    // Act: parse both invalid user config documents.
    let repo_err = parse_user_config(bad_local_repo).unwrap_err().to_string();
    let storage_err = parse_user_config(bad_storage).unwrap_err().to_string();

    // Assert: explicit diagnostics reject local_repo() and negative integers.
    assert!(
        repo_err.contains("local_repo() is only allowed in .weld.local, not config.weld"),
        "{repo_err}"
    );
    assert!(
        storage_err.contains("non-negative integer"),
        "{storage_err}"
    );
}

#[test]
fn user_config_path_precedence_respects_env_disable_and_fallbacks() {
    // Arrange: synthetic env lookup closures for each platform fallback tier.
    let disabled = |name: &str| (name == "WELD_CONFIG").then(|| OsString::from(""));
    let explicit = |name: &str| (name == "WELD_CONFIG").then(|| OsString::from("/custom/weld.cfg"));
    let xdg = |name: &str| match name {
        "XDG_CONFIG_HOME" => Some(OsString::from("/xdg")),
        "HOME" => Some(OsString::from("/home/u")),
        _ => None,
    };
    let home = |name: &str| (name == "HOME").then(|| OsString::from("/home/u"));
    let appdata = |name: &str| match name {
        "APPDATA" => Some(OsString::from("/appdata")),
        "USERPROFILE" => Some(OsString::from("/profile")),
        _ => None,
    };
    let profile = |name: &str| (name == "USERPROFILE").then(|| OsString::from("/profile"));

    // Act: resolve user config paths across every fallback branch.
    let disabled_res = user_config_path_from(&disabled);
    let explicit_res = user_config_path_from(&explicit);
    let xdg_res = user_config_path_from(&xdg);
    let home_res = user_config_path_from(&home);
    let appdata_res = user_config_path_from(&appdata);
    let profile_res = user_config_path_from(&profile);

    // Assert: empty WELD_CONFIG disables loading and fallback order matches contract.
    assert_eq!(disabled_res, None);
    assert_eq!(explicit_res, Some(PathBuf::from("/custom/weld.cfg")));
    assert_eq!(xdg_res, Some(PathBuf::from("/xdg/weld/config.weld")));
    assert_eq!(
        home_res,
        Some(PathBuf::from("/home/u/.config/weld/config.weld"))
    );
    assert_eq!(
        appdata_res,
        Some(PathBuf::from("/appdata/weld/config.weld"))
    );
    assert_eq!(
        profile_res,
        Some(PathBuf::from("/profile/.config/weld/config.weld"))
    );
}

#[test]
fn checkout_rev_uppercase_sha_returns_error() {
    // Arrange: an uppercase 40-character hex commit SHA.
    let tmp = TempDir::new().unwrap();
    let cache = GitCache::new(tmp.path().join("cache"));
    let upper_sha = "A".repeat(40);

    // Act: attempt to check out the uppercase SHA.
    let result = cache.checkout_rev("https://example.invalid/repo.git", &upper_sha, true);

    // Assert: uppercase hex SHAs are rejected strictly.
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("lowercase"));
}

#[test]
fn parse_manifest_top_level_for_and_if_are_rejected() {
    // Arrange: manifests containing top-level control-flow statements.
    let repo_for = "for x in [\"a\"]:\n    local_dep(x, \"../a\")\n";
    let repo_if = "if True:\n    repo(name = \"bad\")\n";
    let ws_if = "if True:\n    local_repo(\"a\", \"../a\")\n";
    let valid_repo = "repo(name = \"ok\")\nlocal_dep(\"a\", \"../a\")\n";

    // Act: parse the invalid and valid manifests.
    let err_for = parse_repo_manifest(repo_for);
    let err_if = parse_repo_manifest(repo_if);
    let err_ws = parse_workspace_manifest(ws_if);
    let ok = parse_repo_manifest(valid_repo);

    // Assert: top-level for/if statements fail cleanly while declarative calls succeed.
    assert!(err_for.is_err());
    assert!(err_if.is_err());
    assert!(err_ws.is_err());
    assert!(ok.is_ok(), "{:?}", ok.err());
}

#[test]
fn parse_local_config_rejects_legacy_remote_cache_alias() {
    // Arrange: a .weld.local snippet using the removed remote_cache() builtin.
    let doc = r#"remote_cache("127.0.0.1:9090", upload = True, tls = False)"#;

    // Act: parse the local configuration.
    let err = parse_local_config(doc).unwrap_err();

    // Assert: legacy alias is rejected cleanly.
    assert!(err.to_string().contains("remote_cache"), "{err}");
}

#[test]
fn resolve_workspace_manifest_in_parent_dir_resolves_relative_to_workspace_dir() {
    // Arrange: parent workspace holding WELD with a sibling lib and nested member app.
    let tmp = TempDir::new().unwrap();
    let ws = canonicalize_clean(tmp.path()).unwrap();
    let app = ws.join("app");
    let lib = ws.join("lib");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&lib).unwrap();
    fs::write(
        ws.join("WELD"),
        r#"workspace(members = ["app"], repos = {"lib": "lib"})
"#,
    )
    .unwrap();
    fs::write(
        app.join("WELD"),
        r#"repo(name = "app")
git_dep(name = "lib", url = "https://example.invalid/lib.git", rev = "0123456789012345678901234567890123456789")
"#,
    )
    .unwrap();
    fs::write(lib.join("WELD"), "repo(name = \"lib\")\n").unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));

    // Act: resolve from inside the nested member repo directory.
    let graph = resolver.resolve(&app, &ResolveOptions::default()).unwrap();

    // Assert: workspace repo path resolved relative to WELD directory, not app/.
    let lib_id = graph.resolve_alias(&RepoId::root(), "lib").unwrap();
    assert_eq!(graph.get(&lib_id).unwrap().root_dir, lib);
}

#[test]
fn parse_manifest_rejects_mixing_repo_and_workspace_declarations() {
    // Arrange: a WELD file combining repo() with workspace() and another combining git_dep() with local_repo().
    let mixed_ws = "repo(name = \"a\")\nworkspace(members = [\"sub\"])\n";
    let mixed_override =
        "git_dep(\"x\", \"https://example.com/x.git\")\nlocal_repo(\"x\", \"../x\")\n";

    // Act: parse both mixed manifests.
    let res_ws = parse_manifest(mixed_ws);
    let res_override = parse_manifest(mixed_override);

    // Assert: mixing repository and workspace declarations fails explicitly.
    assert!(res_ws.is_err());
    assert!(res_override.is_err());
}

#[test]
fn parse_manifest_supports_persistence_and_watcher_modes() {
    // Arrange: valid WELD and .weld.local documents plus invalid mode strings.
    let weld = "repo(name = \"app\")\npersistence(mode = \"on_demand\")\nwatcher(mode = \"vcs\")\n";
    let local = "persistence(mode = \"on_success\")\nwatcher(mode = \"os\")\n";

    // Act: parse valid and invalid manifests.
    let repo = parse_repo_manifest(weld).unwrap();
    let cfg = parse_local_config(local).unwrap();
    let bad_p = parse_repo_manifest("persistence(mode = \"later\")\n");
    let bad_w = parse_local_config("watcher(mode = \"poll\")\n");

    // Assert: valid modes parse cleanly and unknown modes fail fast.
    assert_eq!(repo.persistence, Some(PersistencePolicy::OnDemand));
    assert_eq!(repo.watcher, Some(WatcherMode::Vcs));
    assert_eq!(cfg.persistence, Some(PersistencePolicy::OnSuccess));
    assert_eq!(cfg.watcher, Some(WatcherMode::Os));
    assert!(bad_p.is_err());
    assert!(bad_w.is_err());
}

#[test]
fn find_workspace_manifest_invalid_starlark_returns_error() {
    // Arrange: nested subdirectory under a directory containing a syntactically broken WELD file.
    let dir = TempDir::new().unwrap();
    let nested = dir.path().join("pkg").join("sub");
    fs::create_dir_all(&nested).unwrap();
    fs::write(dir.path().join("WELD"), "workspace(name = \"bad\"\n").unwrap();

    // Act: walk upward looking for a workspace manifest.
    let result = find_workspace_manifest(&nested);

    // Assert: syntax errors propagate instead of being silently ignored.
    assert!(result.is_err());
}

#[test]
fn parse_config_supports_i64_values_beyond_i32() {
    // Arrange: repo() and config() documents with integers exceeding i32::MAX.
    let repo_doc = r#"repo(name = "big", config = {"limits": {"max_bytes": 5000000000}})"#;
    let local_doc = r#"config(limits = {"min_bytes": -5000000000})"#;

    // Act: parse both manifest documents.
    let repo = parse_repo_manifest(repo_doc).unwrap();
    let local = parse_local_config(local_doc).unwrap();

    // Assert: full 64-bit integer values are preserved as decimal strings.
    assert_eq!(repo.config["limits"]["max_bytes"], "5000000000");
    assert_eq!(local.config["limits"]["min_bytes"], "-5000000000");
}

#[test]
fn parse_manifest_rejects_empty_remote_cache_address() {
    // Arrange: cache() declarations with empty and whitespace-only endpoints.
    let empty_repo = r#"repo(name = "app", remote_cache = cache(""))"#;
    let blank_local = r#"cache("   ")"#;

    // Act: attempt to parse both manifests.
    let repo_res = parse_repo_manifest(empty_repo);
    let local_res = parse_local_config(blank_local);

    // Assert: empty endpoints fail at manifest parse time.
    assert!(repo_res.is_err());
    assert!(local_res.is_err());
}

#[test]
fn resolve_root_override_depending_on_alias_origin_detects_cycle() {
    // Arrange: root overrides a Git dep URL with a local repo that itself depends on that Git URL.
    let tmp = TempDir::new().unwrap();
    let lib_url = "https://example.invalid/lib.git";
    let rev = "0".repeat(40);
    let local_lib = tmp.path().join("local_lib");
    fs::create_dir_all(&local_lib).unwrap();
    fs::write(
        local_lib.join("WELD"),
        format!(
            "repo(name = \"local_lib\")\ngit_dep(\"self_ref\", \"{lib_url}\", rev = \"{rev}\")\n"
        ),
    )
    .unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        format!("repo(name = \"root\")\ngit_dep(\"lib\", \"{lib_url}\", rev = \"{rev}\")\n"),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        overrides: BTreeMap::from([("lib".to_string(), local_lib)]),
        ..ResolveOptions::default()
    };

    // Act: attempt to resolve the overridden cyclic graph.
    let err = resolver.resolve(&root, &options).unwrap_err().to_string();

    // Assert: cycle through the root override's Git alias is rejected explicitly.
    assert!(err.contains("cycle detected"), "unexpected: {err}");
}

#[test]
fn inspect_workspace_shared_member_and_repo_reports_name_and_conflicts() {
    // Arrange: workspace where `app` appears in both `members` and `repos`, conflicting with `lib`.
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path();
    let app = ws.join("app");
    let lib = ws.join("lib");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&lib).unwrap();
    fs::write(
        ws.join("WELD"),
        "workspace(members = [\"app\", \"lib\"], repos = {\"app_alias\": \"app\"})\n",
    )
    .unwrap();
    fs::write(
        app.join("WELD"),
        format!(
            "repo(name = \"app\")\ngit_dep(\"dep\", \"https://example.invalid/dep.git\", rev = \"{}\")\n",
            "a".repeat(40)
        ),
    )
    .unwrap();
    fs::write(
        lib.join("WELD"),
        format!(
            "repo(name = \"lib\")\ngit_dep(\"dep\", \"https://example.invalid/dep.git\", rev = \"{}\")\n",
            "b".repeat(40)
        ),
    )
    .unwrap();

    // Act: inspect the workspace manifest.
    let report = inspect_workspace(ws).unwrap();

    // Assert: repo_name is preserved for the shared entry and the pin conflict is reported once.
    assert_eq!(report.repos.len(), 1);
    assert_eq!(report.repos[0].repo_name.as_deref(), Some("app"));
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].pins.len(), 2);
}

#[test]
fn find_repo_root_explicit_regular_file_returns_error() {
    // Arrange: a regular file path instead of a directory.
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("WELD");
    fs::write(&file_path, "").unwrap();

    // Act: pass the regular file as explicit `--repo`.
    let err = find_repo_root(Some(&file_path), tmp.path()).unwrap_err();

    // Assert: explicit non-directory path is rejected immediately.
    assert!(
        err.to_string().contains("not a directory"),
        "unexpected error: {err}"
    );
}

#[cfg(unix)]
#[test]
fn checkout_rev_escaping_symlink_in_archive_returns_error() {
    // Arrange: git repo committing a symlink pointing outside the checkout root.
    let tmp = TempDir::new().unwrap();
    let origin = tmp.path().join("origin");
    fs::create_dir_all(&origin).unwrap();
    run_git(&origin, &["init", "-b", "main"]);
    run_git(&origin, &["config", "user.name", "Test User"]);
    run_git(&origin, &["config", "user.email", "test@example.com"]);
    symlink("/etc/passwd", origin.join("WELD")).unwrap();
    run_git(&origin, &["add", "."]);
    run_git(&origin, &["commit", "-m", "bad symlink"]);
    let rev = run_git(&origin, &["rev-parse", "HEAD"]);
    let cache = GitCache::new(tmp.path().join("cache"));

    // Act: check out the revision containing the escaping symlink.
    let err = cache
        .checkout_rev(&file_url(&origin), &rev, false)
        .unwrap_err();

    // Assert: archive extraction rejects the escaping symlink target.
    assert!(
        format!("{err:#}").contains("unsafe symlink target"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn checkout_rev_missing_commit_on_reachable_remote_reports_not_found() {
    // Arrange: reachable local git remote that does not contain the requested commit SHA.
    let tmp = TempDir::new().unwrap();
    let origin = tmp.path().join("origin");
    init_git_repo(&origin, &[("WELD", "repo(name = \"origin\")\n")]);
    let cache = GitCache::new(tmp.path().join("cache"));
    let missing_sha = "0".repeat(40);

    // Act: attempt to fetch the non-existent commit SHA from the reachable remote.
    let err = cache
        .checkout_rev(&file_url(&origin), &missing_sha, false)
        .unwrap_err();

    // Assert: error explains that the commit was not found instead of trailing with an empty stderr.
    assert!(
        err.to_string().contains("not found as a commit object"),
        "unexpected error: {err}"
    );
}

#[test]
fn resolve_root_override_visited_transitively_stamps_manifest_once() {
    // Arrange: root overrides git dep `lib` to `local_lib`, reached first via `app` and then from root.
    let tmp = TempDir::new().unwrap();
    let local_lib = tmp.path().join("local_lib");
    fs::create_dir_all(&local_lib).unwrap();
    fs::write(local_lib.join("WELD"), "repo(name = \"local_lib\")\n").unwrap();
    let mid = tmp.path().join("mid");
    fs::create_dir_all(&mid).unwrap();
    let unreachable = "https://example.invalid/unreachable.git";
    fs::write(
        mid.join("WELD"),
        format!(
            "repo(name = \"mid\")\ngit_dep(\"lib\", \"{unreachable}\", rev = \"{}\")\n",
            "0".repeat(40)
        ),
    )
    .unwrap();
    let root = tmp.path().join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        format!(
            "local_dep(\"app\", \"{}\")\ngit_dep(\"lib\", \"{unreachable}\", rev = \"{}\")\n",
            starlark_path(&mid),
            "0".repeat(40),
        ),
    )
    .unwrap();
    let resolver = DefaultRepoResolver::new(GitCache::new(tmp.path().join("cache")));
    let options = ResolveOptions {
        overrides: BTreeMap::from([("lib".to_string(), local_lib.clone())]),
        ..ResolveOptions::default()
    };

    // Act: resolve tracked so inspected manifest stamps are returned.
    let (_graph, stamped) = resolver.resolve_tracked(&root, &options).unwrap();
    let lib_manifest = canonicalize_clean(&local_lib).unwrap().join("WELD");
    let count = stamped
        .iter()
        .filter(|(path, _)| *path == lib_manifest)
        .count();

    // Assert: the overridden manifest is read and stamped only once.
    assert_eq!(count, 1);
}

#[test]
fn parse_manifest_install_rejected_in_weld_allowed_in_config_weld() {
    // Arrange: prepare repo and user config snippets invoking install(bin_dir = ...).
    let snippet = "install(bin_dir = \"~/my-bin\")\n";

    // Act: parse the snippet as WELD vs config.weld vs .weld.local.
    let weld_res = parse_repo_manifest(snippet);
    let user_cfg = parse_user_config(snippet).unwrap();
    let local_cfg = parse_local_config(snippet).unwrap();

    // Assert: repo WELD rejects install(), while user and local configs accept it.
    assert!(weld_res.is_err());
    assert_eq!(user_cfg.install.bin_dir.as_deref(), Some("~/my-bin"));
    assert_eq!(local_cfg.install.bin_dir.as_deref(), Some("~/my-bin"));
}

#[test]
fn load_effective_install_config_local_overrides_user_config() {
    // Arrange: write user config.weld and repo .weld.local with different bin_dir values.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let user_cfg = tmp.path().join("config.weld");
    fs::write(&user_cfg, "install(bin_dir = \"~/user-bin\")\n").unwrap();
    fs::write(
        repo.join(".weld.local"),
        "install(bin_dir = \"~/local-bin\")\n",
    )
    .unwrap();

    // Act: resolve effective install config with and without repo_root.
    let user_only = load_effective_install_config(None, Some(&user_cfg)).unwrap();
    let layered = load_effective_install_config(Some(&repo), Some(&user_cfg)).unwrap();

    // Assert: local config overlays user config when repo_root is provided.
    assert_eq!(user_only.bin_dir.as_deref(), Some("~/user-bin"));
    assert_eq!(layered.bin_dir.as_deref(), Some("~/local-bin"));
}

#[test]
fn resolve_git_rev_head_branch_annotated_tag_and_offline_sha() {
    // Arrange: initialize a local Git repo with two commits, an annotated tag, and a branch.
    let tmp = TempDir::new().unwrap();
    let remote = tmp.path().join("remote");
    let first_sha = init_git_repo(&remote, &[("a.txt", "v1")]);
    run_git(&remote, &["tag", "-a", "v1.0", "-m", "release v1.0"]);
    let tag_obj_sha = run_git(&remote, &["rev-parse", "refs/tags/v1.0"]);
    assert_ne!(tag_obj_sha, first_sha);
    fs::write(remote.join("a.txt"), "v2").unwrap();
    run_git(&remote, &["add", "."]);
    run_git(&remote, &["commit", "-q", "-m", "second"]);
    let head_sha = run_git(&remote, &["rev-parse", "HEAD"]);
    let cache = GitCache::new(tmp.path().join("cache"));
    let url = remote.to_str().unwrap();

    // Act: resolve HEAD, branch, annotated tag, offline SHA, and offline ref.
    let resolved_head = cache.resolve_git_rev(url, None, false).unwrap();
    let resolved_branch = cache.resolve_git_rev(url, Some("main"), false).unwrap();
    let resolved_tag = cache.resolve_git_rev(url, Some("v1.0"), false).unwrap();
    let resolved_offline_sha = cache.resolve_git_rev(url, Some(&first_sha), true).unwrap();
    let offline_ref_err = cache.resolve_git_rev(url, Some("main"), true);
    let offline_head_err = cache.resolve_git_rev(url, None, true);

    // Assert: annotated tags peel to the commit SHA and offline mode accepts only full SHAs.
    assert_eq!(resolved_head, head_sha);
    assert_eq!(resolved_branch, head_sha);
    assert_eq!(resolved_tag, first_sha);
    assert_eq!(resolved_offline_sha, first_sha);
    assert!(offline_ref_err.is_err());
    assert!(offline_head_err.is_err());
}

#[test]
fn resolve_refresh_deps_updates_selected_or_all_branch_deps_preserving_pinned_rev() {
    // Arrange: two remote git repos (dep_a branch-tracked, dep_b branch-tracked, dep_c rev-pinned), locked at v1, then advanced to v2.
    let tmp = TempDir::new().unwrap();
    let base = canonicalize_clean(tmp.path()).unwrap();
    let remote_a = base.join("remote_a");
    let remote_b = base.join("remote_b");
    let remote_c = base.join("remote_c");
    let root = base.join("root");
    let a_v1 = init_git_repo(
        &remote_a,
        &[("WELD", "repo(name = \"dep_a\")\n"), ("ver.txt", "v1\n")],
    );
    let b_v1 = init_git_repo(
        &remote_b,
        &[("WELD", "repo(name = \"dep_b\")\n"), ("ver.txt", "v1\n")],
    );
    let c_v1 = init_git_repo(
        &remote_c,
        &[("WELD", "repo(name = \"dep_c\")\n"), ("ver.txt", "v1\n")],
    );
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        format!(
            "repo(name = \"app\")\ngit_dep(\"dep_a\", \"{}\", branch = \"main\")\ngit_dep(\"dep_b\", \"{}\", branch = \"main\")\ngit_dep(\"dep_c\", \"{}\", rev = \"{c_v1}\")\n",
            starlark_path(&remote_a),
            starlark_path(&remote_b),
            starlark_path(&remote_c),
        ),
    )
    .unwrap();
    let lock = LockFile {
        version: LOCK_VERSION,
        repos: vec![
            LockedRepo {
                name: "dep_a".to_string(),
                origin: starlark_path(&remote_a),
                subdir: None,
                rev: a_v1.clone(),
            },
            LockedRepo {
                name: "dep_b".to_string(),
                origin: starlark_path(&remote_b),
                subdir: None,
                rev: b_v1.clone(),
            },
            LockedRepo {
                name: "dep_c".to_string(),
                origin: starlark_path(&remote_c),
                subdir: None,
                rev: c_v1.clone(),
            },
        ],
    };
    fs::write(root.join(LOCK_FILE_NAME), format_lock_file(&lock)).unwrap();
    for dir in [&remote_a, &remote_b, &remote_c] {
        fs::write(dir.join("ver.txt"), "v2\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-m", "v2"]);
    }
    let a_v2 = run_git(&remote_a, &["rev-parse", "HEAD"]);
    let b_v2 = run_git(&remote_b, &["rev-parse", "HEAD"]);
    let resolver = DefaultRepoResolver::new(GitCache::new(base.join("cache")));
    let base_opts = ResolveOptions {
        trusted_branch_fetch: true,
        ..ResolveOptions::default()
    };

    // Act: resolve with RefreshDeps::None, RefreshDeps::Only(dep_a), and RefreshDeps::All.
    let kept = resolver.resolve(&root, &base_opts).unwrap();
    let only_a = resolver
        .resolve(
            &root,
            &ResolveOptions {
                refresh_deps: RefreshDeps::Only(BTreeSet::from(["dep_a".to_string()])),
                ..base_opts.clone()
            },
        )
        .unwrap();
    let all = resolver
        .resolve(
            &root,
            &ResolveOptions {
                refresh_deps: RefreshDeps::All,
                ..base_opts
            },
        )
        .unwrap();

    // Assert: None preserves lock, Only updates dep_a only, All updates branch deps while keeping pinned dep_c.
    let rev_of = |graph: &RepoGraph, name: &str| {
        graph
            .get(&RepoId::parse(name).unwrap())
            .unwrap()
            .rev
            .clone()
            .unwrap()
    };
    assert_eq!(rev_of(&kept, "dep_a"), a_v1);
    assert_eq!(rev_of(&kept, "dep_b"), b_v1);
    assert_eq!(rev_of(&kept, "dep_c"), c_v1);
    assert_eq!(rev_of(&only_a, "dep_a"), a_v2);
    assert_eq!(rev_of(&only_a, "dep_b"), b_v1);
    assert_eq!(rev_of(&only_a, "dep_c"), c_v1);
    assert_eq!(rev_of(&all, "dep_a"), a_v2);
    assert_eq!(rev_of(&all, "dep_b"), b_v2);
    assert_eq!(rev_of(&all, "dep_c"), c_v1);
}

#[test]
fn resolve_refresh_deps_handles_diamond_order_and_repo_name_alias_mismatch() {
    // Arrange: diamond graph where `aaa` depends on `shared_repo` under alias `common` and root depends on it under `zzz`.
    let tmp = TempDir::new().unwrap();
    let base = canonicalize_clean(tmp.path()).unwrap();
    let remote_shared = base.join("remote_shared");
    let remote_aaa = base.join("remote_aaa");
    let root = base.join("root");
    let shared_v1 = init_git_repo(
        &remote_shared,
        &[
            ("WELD", "repo(name = \"shared_repo\")\n"),
            ("v.txt", "v1\n"),
        ],
    );
    let aaa_manifest = format!(
        "repo(name = \"aaa\")\ngit_dep(\"common\", \"{}\", branch = \"main\")\n",
        starlark_path(&remote_shared)
    );
    let aaa_v1 = init_git_repo(&remote_aaa, &[("WELD", &aaa_manifest)]);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("WELD"),
        format!(
            "repo(name = \"app\")\ngit_dep(\"aaa\", \"{}\", branch = \"main\")\ngit_dep(\"zzz\", \"{}\", branch = \"main\")\n",
            starlark_path(&remote_aaa),
            starlark_path(&remote_shared),
        ),
    )
    .unwrap();
    let lock = LockFile {
        version: LOCK_VERSION,
        repos: vec![
            LockedRepo {
                name: "aaa".to_string(),
                origin: starlark_path(&remote_aaa),
                subdir: None,
                rev: aaa_v1,
            },
            LockedRepo {
                name: "shared_repo".to_string(),
                origin: starlark_path(&remote_shared),
                subdir: None,
                rev: shared_v1,
            },
        ],
    };
    fs::write(root.join(LOCK_FILE_NAME), format_lock_file(&lock)).unwrap();
    fs::write(remote_shared.join("v.txt"), "v2\n").unwrap();
    run_git(&remote_shared, &["add", "."]);
    run_git(&remote_shared, &["commit", "-m", "v2"]);
    let shared_v2 = run_git(&remote_shared, &["rev-parse", "HEAD"]);
    let resolver = DefaultRepoResolver::new(GitCache::new(base.join("cache")));
    let base_opts = ResolveOptions {
        trusted_branch_fetch: true,
        ..ResolveOptions::default()
    };

    // Act: refresh by root alias `zzz` (visited after `aaa -> common`) and by canonical repo name `shared_repo`.
    let by_alias = resolver
        .resolve(
            &root,
            &ResolveOptions {
                refresh_deps: RefreshDeps::Only(BTreeSet::from(["zzz".to_string()])),
                ..base_opts.clone()
            },
        )
        .unwrap();
    let by_name = resolver
        .resolve(
            &root,
            &ResolveOptions {
                refresh_deps: RefreshDeps::Only(BTreeSet::from(["shared_repo".to_string()])),
                ..base_opts
            },
        )
        .unwrap();

    // Assert: both selectors refresh `shared_repo` to v2 despite alphabetical DFS visiting `aaa -> common` first.
    let shared_id = RepoId::parse("shared_repo").unwrap();
    assert_eq!(
        by_alias.get(&shared_id).unwrap().rev.as_deref(),
        Some(shared_v2.as_str())
    );
    assert_eq!(
        by_name.get(&shared_id).unwrap().rev.as_deref(),
        Some(shared_v2.as_str())
    );
}
