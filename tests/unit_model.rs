use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;

use tempfile::tempdir;

use crate::config::ConfigId;
use crate::fs_util::short_hash;
use crate::model::ActionFailure;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::Digest;
use crate::model::Key;
use crate::model::ProviderMap;
use crate::model::RepoId;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::TraversalOrder;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::Visibility;
use crate::model::format_cycle;
use crate::model::label::infer_current_package;
use crate::model::label::scan_embedded_locations;
use crate::model::validate_manifest_symlinks;

fn sample_configured(repo: &str, pkg: &str, name: &str, cfg: &str) -> ConfiguredLabel {
    ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::parse(repo).unwrap(), pkg, name).unwrap(),
        config: ConfigId(cfg.to_string()),
    }
}

fn empty_tset_node(deps: Vec<String>) -> TSetNode {
    TSetNode {
        value: None,
        deps,
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
        json_projection_inputs: BTreeMap::new(),
    }
}

#[test]
fn key_encode_decode_round_trip_preserves_all_variants() {
    // Arrange: representative keys covering all 14 variants including special characters.
    let target = CanonicalLabel::new(RepoId::parse("ext").unwrap(), "pkg/sub", "app").unwrap();
    let owner = sample_configured("ext", "pkg/sub", "app", "0123456789abcdef");
    let keys = vec![
        Key::SourceFile {
            repo: RepoId::root(),
            path: "src/a:b.txt".to_string(),
        },
        Key::PackageDir {
            repo: RepoId::parse("ext").unwrap(),
            pkg: "pkg/sub".to_string(),
        },
        Key::RepoPackages {
            repo: RepoId::root(),
        },
        Key::ConfigValue {
            repo: None,
            section: "rust".to_string(),
            key: "opt_level".to_string(),
        },
        Key::HostFile {
            path: "/usr/bin/cc".to_string(),
        },
        Key::BzlModule {
            repo: RepoId::root(),
            path: "rules/defs.bzl".to_string(),
        },
        Key::BuildPackage {
            repo: RepoId::root(),
            pkg: "pkg".to_string(),
        },
        Key::TargetDecl { label: target },
        Key::TargetAnalysis {
            label: owner.clone(),
        },
        Key::ActionExec {
            owner: owner.clone(),
            action_idx: 2,
        },
        Key::ArtifactProjection {
            owner: owner.clone(),
            action_idx: 2,
            output_short_path: "out_dir".to_string(),
            sub_path: "nested/file.o".to_string(),
        },
        Key::MapDiscover {
            owner: owner.clone(),
            map_name: "cases".to_string(),
        },
        Key::MapItem {
            owner: owner.clone(),
            map_name: "cases".to_string(),
            item_id: "case::1[a]".to_string(),
        },
        Key::DynamicPlan {
            owner,
            dynamic_idx: 1,
        },
    ];

    // Act: encode and decode every key variant.
    let decoded: Vec<Key> = keys
        .iter()
        .map(|k| Key::decode(&k.encode()).unwrap())
        .collect();

    // Assert: every decoded key round-trips identically.
    assert_eq!(decoded, keys);
}

#[test]
fn artifact_projection_different_output_short_paths_encode_distinctly() {
    // Arrange: two projections from the same multi-output action targeting different dir outputs.
    let owner = sample_configured("", "pkg", "gen", "0123456789abcdef");
    let first = Key::ArtifactProjection {
        owner: owner.clone(),
        action_idx: 0,
        output_short_path: "dir_a".to_string(),
        sub_path: "same.txt".to_string(),
    };
    let second = Key::ArtifactProjection {
        owner,
        action_idx: 0,
        output_short_path: "dir_b".to_string(),
        sub_path: "same.txt".to_string(),
    };

    // Act: encode both projection keys.
    let encoded_first = first.encode();
    let encoded_second = second.encode();

    // Assert: distinct outputs never collide on key encoding.
    assert_ne!(encoded_first, encoded_second);
}

#[test]
fn artifact_id_canonical_rel_path_separates_source_ext_declared_and_projected() {
    // Arrange: root source, external source, declared artifact, and projected sub-artifact.
    let root_src = ArtifactId::Source {
        repo: RepoId::root(),
        path: "src/main.rs".to_string(),
        package: String::new(),
    };
    let ext_src = ArtifactId::Source {
        repo: RepoId::parse("dep").unwrap(),
        path: "lib.rs".to_string(),
        package: String::new(),
    };
    let declared = ArtifactId::Declared {
        owner: sample_configured("", "pkg/sub", "bin", "abcdef0123456789"),
        action_idx: 0,
        short_path: "out.bin".to_string(),
        is_dir: false,
    };
    let projected = ArtifactId::Projected {
        base: Box::new(declared.clone()),
        sub_path: "dir/item.txt".to_string(),
    };

    // Act: compute canonical relative paths for all four artifacts.
    let root_path = root_src.canonical_rel_path();
    let ext_path = ext_src.canonical_rel_path();
    let decl_path = declared.canonical_rel_path();
    let proj_path = projected.canonical_rel_path();

    // Assert: each namespace follows the documented layout contract.
    let cfg_prefix = format!("weld-out/gen/{}/", short_hash("abcdef0123456789"));
    assert_eq!(root_path, "src/main.rs");
    assert!(ext_path.starts_with("weld-out/ext/") && ext_path.ends_with("/lib.rs"));
    assert!(decl_path.starts_with(&cfg_prefix) && decl_path.ends_with("/2/pkg/sub/bin/out.bin"));
    assert_eq!(proj_path, format!("{decl_path}/dir/item.txt"));
}

#[test]
fn artifact_id_projected_flattens_and_resolves_nested_base_declared() {
    // Arrange: a declared directory artifact projected via helper and via raw nested variants.
    let owner = sample_configured("", "pkg", "bundle", "abcdef0123456789");
    let declared = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 7,
        short_path: "bundle".to_string(),
        is_dir: true,
    };
    let raw_nested = ArtifactId::Projected {
        base: Box::new(ArtifactId::Projected {
            base: Box::new(declared.clone()),
            sub_path: "a".to_string(),
        }),
        sub_path: "b".to_string(),
    };

    // Act: build a chained projection via `ArtifactId::projected` and resolve both forms.
    let flattened = ArtifactId::projected(
        ArtifactId::projected(declared.clone(), "a".to_string()),
        "b".to_string(),
    );
    let flat_resolved = flattened.base_declared_with_subpath();
    let nested_resolved = raw_nested.base_declared_with_subpath();

    // Assert: helper flattens into one `Projected` node and both resolve to `(owner, 7, "bundle", "a/b")`.
    assert_eq!(flattened.short_path(), "a/b");
    assert_eq!(
        flattened,
        ArtifactId::Projected {
            base: Box::new(declared),
            sub_path: "a/b".to_string(),
        }
    );
    assert_eq!(
        flat_resolved,
        Some((&owner, 7, "bundle", "a/b".to_string()))
    );
    assert_eq!(
        nested_resolved,
        Some((&owner, 7, "bundle", "a/b".to_string()))
    );
}

#[test]
fn tree_manifest_from_entries_sorts_deterministically() {
    // Arrange: identical directory entries provided in opposite orders.
    let first_entry = TreeEntry {
        rel_path: "b.txt".to_string(),
        digest: Digest {
            sha256: "bbb".to_string(),
            size_bytes: 2,
        },
        executable: false,
        symlink_target: None,
    };
    let second_entry = TreeEntry {
        rel_path: "a.txt".to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: 5,
        },
        executable: true,
        symlink_target: None,
    };

    // Act: build manifests from reversed orderings.
    let left = TreeManifest::from_entries(vec![first_entry.clone(), second_entry.clone()]).unwrap();
    let right = TreeManifest::from_entries(vec![second_entry, first_entry]).unwrap();

    // Assert: sorted entries, tree digest, and aggregate byte size are identical.
    assert_eq!(left, right);
    assert_eq!(left.entries[0].rel_path, "a.txt");
    assert_eq!(left.tree_digest.size_bytes, 7);
}

#[test]
fn tree_manifest_from_entries_duplicate_rel_path_returns_error() {
    // Arrange: two entries sharing the same relative path.
    let entry = TreeEntry {
        rel_path: "dup.txt".to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: 1,
        },
        executable: false,
        symlink_target: None,
    };

    // Act: construct manifest with duplicate path entries.
    let result = TreeManifest::from_entries(vec![entry.clone(), entry]);

    // Assert: duplicate paths are rejected.
    assert!(result.is_err());
}

#[test]
fn tree_manifest_from_entries_file_and_dir_prefix_collision_returns_error() {
    // Arrange: file "a", unrelated sibling "a-mid" sorting in between, and nested "a/b".
    let make = |rel: &str| TreeEntry {
        rel_path: rel.to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: 1,
        },
        executable: false,
        symlink_target: None,
    };

    // Act: construct manifest with the colliding paths.
    let result = TreeManifest::from_entries(vec![make("a"), make("a-mid"), make("a/b")]);

    // Assert: file-vs-directory prefix collision is rejected despite intervening sibling.
    assert!(result.is_err());
}

#[test]
fn tree_manifest_from_entries_large_sizes_saturates_without_overflow() {
    // Arrange: two entries whose byte sizes exceed `u64::MAX`.
    let first = TreeEntry {
        rel_path: "a.bin".to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: u64::MAX,
        },
        executable: false,
        symlink_target: None,
    };
    let second = TreeEntry {
        rel_path: "b.bin".to_string(),
        digest: Digest {
            sha256: "bbb".to_string(),
            size_bytes: 10,
        },
        executable: false,
        symlink_target: None,
    };

    // Act: build manifest aggregating both sizes.
    let manifest = TreeManifest::from_entries(vec![first, second]).unwrap();

    // Assert: total size saturates at `u64::MAX`.
    assert_eq!(manifest.tree_digest.size_bytes, u64::MAX);
}

#[test]
fn visibility_is_visible_to_respects_package_patterns_and_repo_bounds() {
    // Arrange: owner in root `//libs:core` and callers in same pkg, sub pkg, and external repo.
    let owner = CanonicalLabel::new(RepoId::root(), "libs", "core").unwrap();
    let same_pkg = CanonicalLabel::new(RepoId::root(), "libs", "other").unwrap();
    let sub_pkg = CanonicalLabel::new(RepoId::root(), "libs/sub", "app").unwrap();
    let ext_repo = CanonicalLabel::new(RepoId::parse("ext").unwrap(), "libs/sub", "app").unwrap();
    let subtree_vis = Visibility::Patterns(vec!["//libs/...".to_string()]);

    // Act & Assert: evaluate Private, Public, and subtree pattern visibility.
    assert!(Visibility::Private.is_visible_to(&same_pkg, &owner));
    assert!(!Visibility::Private.is_visible_to(&sub_pkg, &owner));
    assert!(Visibility::Public.is_visible_to(&ext_repo, &owner));
    assert!(subtree_vis.is_visible_to(&sub_pkg, &owner));
    assert!(!subtree_vis.is_visible_to(&ext_repo, &owner));
}

#[test]
fn visibility_validate_malformed_patterns_returns_error() {
    // Arrange: malformed visibility patterns including triple-slash recursive and subtarget.
    let repo = RepoId::root();
    let cases = ["///...", "//pkg:app[out]", "not-a-label", ":local"];

    // Act: validate each pattern individually.
    let results: Vec<_> = cases
        .into_iter()
        .map(|pat| Visibility::Patterns(vec![pat.to_string()]).validate(&repo))
        .collect();

    // Assert: every malformed pattern fails validation.
    assert!(results.iter().all(Result::is_err));
}

use std::sync::Arc;

#[test]
fn tset_traverse_diamond_deduplicates_across_orders() {
    // Arrange: deduplicated diamond DAG where `root -> [left, right]` and both depend on `leaf`.
    let nodes: BTreeMap<String, Arc<TSetNode>> = BTreeMap::from([
        ("leaf".to_string(), Arc::new(empty_tset_node(Vec::new()))),
        (
            "left".to_string(),
            Arc::new(empty_tset_node(vec!["leaf".to_string()])),
        ),
        (
            "right".to_string(),
            Arc::new(empty_tset_node(vec!["leaf".to_string()])),
        ),
        (
            "root".to_string(),
            Arc::new(empty_tset_node(vec![
                "left".to_string(),
                "right".to_string(),
            ])),
        ),
    ]);
    let tset = TSet {
        root_id: "root".to_string(),
    };
    let resolve = |id: &str| nodes.get(id).cloned();

    // Act: traverse in all four orders.
    let ids = |order| -> Vec<String> {
        tset.traverse(order, &resolve)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };

    // Assert: each node appears once in the expected order.
    assert_eq!(
        ids(TraversalOrder::Preorder),
        ["root", "left", "leaf", "right"]
    );
    assert_eq!(
        ids(TraversalOrder::Postorder),
        ["leaf", "left", "right", "root"]
    );
    assert_eq!(
        ids(TraversalOrder::Topological),
        ["root", "right", "left", "leaf"]
    );
    assert_eq!(ids(TraversalOrder::Bfs), ["root", "left", "right", "leaf"]);
}

#[test]
fn tset_traverse_deep_chain_succeeds_without_stack_overflow() {
    // Arrange: a deep chain of 20,000 nodes that would overflow recursive traversal.
    let count = 20_000usize;
    let mut nodes: BTreeMap<String, Arc<TSetNode>> = BTreeMap::new();
    for idx in 0..count {
        let deps = if idx + 1 < count {
            vec![format!("n{}", idx + 1)]
        } else {
            Vec::new()
        };
        nodes.insert(format!("n{idx}"), Arc::new(empty_tset_node(deps)));
    }
    let tset = TSet {
        root_id: "n0".to_string(),
    };

    // Act: traverse iteratively in postorder.
    let visited = tset.traverse(TraversalOrder::Postorder, &|id| nodes.get(id).cloned());

    // Assert: every node is visited with the deepest dep first and root last.
    assert_eq!(visited.len(), count);
    assert_eq!(visited[0].0, format!("n{}", count - 1));
    assert_eq!(visited[count - 1].0, "n0");
}

#[test]
fn semantic_eq_ignores_action_digest_and_test_run_metadata() {
    // Arrange: two action results differing only in digest and two verdicts differing in timing.
    let mut outputs = BTreeMap::new();
    outputs.insert(
        "out.txt".to_string(),
        ArtifactValue::File {
            digest: Digest {
                sha256: "abc".to_string(),
                size_bytes: 3,
            },
            executable: false,
        },
    );
    let action_a = Value::ActionExec(ActionResultValue {
        action_digest: "d1".to_string(),
        outputs: outputs.clone(),
        duration_ms: 5,
    });
    let action_b = Value::ActionExec(ActionResultValue {
        action_digest: "d2".to_string(),
        outputs,
        duration_ms: 900,
    });
    let verdict_a = Value::MapItem(TestVerdict {
        id: "t1".to_string(),
        outcome: TestOutcome::Pass,
        input_digest: "in".to_string(),
        diagnostics: String::new(),
        stdout: "ok".to_string(),
        stderr: String::new(),
        duration_ms: 10,
        origin_run_id: 1,
    });
    let verdict_b = Value::MapItem(TestVerdict {
        id: "t1".to_string(),
        outcome: TestOutcome::Pass,
        input_digest: "in".to_string(),
        diagnostics: String::new(),
        stdout: "ok".to_string(),
        stderr: String::new(),
        duration_ms: 250,
        origin_run_id: 9,
    });
    let mut providers = ProviderMap::new();
    providers.insert(CanonicalProviderId::default_info(), BTreeMap::new());

    // Act: compare observable semantics.
    let actions_eq = action_a.semantic_eq(&action_b);
    let verdicts_eq = verdict_a.semantic_eq(&verdict_b);

    // Assert: non-semantic metadata differences preserve equality.
    assert!(actions_eq);
    assert!(verdicts_eq);
    assert!(providers.contains(&CanonicalProviderId::default_info()));
}

#[test]
fn format_cycle_repeated_middle_node_renders_loop_only() {
    // Arrange: a traversal stack where node `b` repeats.
    let stack = ["a", "b", "c"];

    // Act: format the detected cycle.
    let text = format_cycle(&stack, &"b");

    // Assert: prefix before the cycle is trimmed and repeated node closes the loop.
    assert_eq!(text, "b -> c -> b");
}

#[test]
fn tree_manifest_from_entries_non_canonical_paths_returns_error() {
    // Arrange: invalid relative paths covering empty, trailing slash, dot, escape, and backslash.
    let make = |rel: &str| TreeEntry {
        rel_path: rel.to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: 1,
        },
        executable: false,
        symlink_target: None,
    };
    let bad_paths = ["", "a/", "a//b", "a/./b", "../x", "a\\b"];

    // Act: build a manifest for each invalid path and a colliding normalized/unnormalized pair.
    let singles: Vec<_> = bad_paths
        .into_iter()
        .map(|path| TreeManifest::from_entries(vec![make(path)]))
        .collect();
    let colliding = TreeManifest::from_entries(vec![make("a/./b"), make("a/b")]);

    // Assert: every non-canonical entry is rejected before hashing.
    assert!(singles.iter().all(Result::is_err));
    assert!(colliding.is_err());
}

#[test]
fn tree_manifest_from_entries_escaping_symlink_returns_error() {
    // Arrange: manifest entry containing a relative symlink that escapes the tree root.
    let entry = TreeEntry {
        rel_path: "link".to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: 0,
        },
        executable: false,
        symlink_target: Some("../sibling".to_string()),
    };

    // Act: construct a TreeManifest from the escaping symlink entry.
    let result = TreeManifest::from_entries(vec![entry]);

    // Assert: TreeManifest::from_entries enforces symlink containment.
    assert!(result.is_err());
}

#[test]
fn validate_manifest_symlinks_duplicate_normalized_path_returns_error() {
    // Arrange: two symlink entries whose normalized relative paths collide, hiding an escape.
    let symlink_entry = |rel: &str, target: &str| TreeEntry {
        rel_path: rel.to_string(),
        digest: Digest {
            sha256: "aaa".to_string(),
            size_bytes: 0,
        },
        executable: false,
        symlink_target: Some(target.to_string()),
    };
    let entries = vec![
        symlink_entry("a/b", "../../escape"),
        symlink_entry("a/./b", "ok"),
    ];

    // Act: validate manifest symlinks directly.
    let result = validate_manifest_symlinks(&entries);

    // Assert: duplicate symlink entry is rejected instead of overwriting the escaping target.
    assert!(result.is_err());
}

#[test]
fn scan_embedded_locations_nested_macros_avoids_truncation_and_finds_inner() {
    // Arrange: inputs containing nested `$(...)` macros and outer non-location wrappers.
    let bad_var = "$(location //pkg:$(var))";
    let bad_nested = "$(location $(foo))";
    let wrapped = "$(echo $(location :bar))";
    let double_location = "$(location $(location :baz))";

    // Act: scan each string for embedded location and exe references.
    let found_var = scan_embedded_locations(bad_var);
    let found_nested = scan_embedded_locations(bad_nested);
    let found_wrapped = scan_embedded_locations(wrapped);
    let found_double = scan_embedded_locations(double_location);

    // Assert: malformed outer macros emit nothing while valid inner macros are discovered.
    assert!(found_var.is_empty());
    assert!(found_nested.is_empty());
    assert_eq!(found_wrapped, vec![(":bar", false)]);
    assert_eq!(found_double, vec![(":baz", false)]);
}

#[test]
fn canonical_label_parse_dot_package_reports_root_target_error() {
    // Arrange: shorthand label pointing at `.` without an explicit `:name`.
    let raw = "//.";

    // Act: parse against the root repository.
    let err = CanonicalLabel::parse(raw, &RepoId::root(), "")
        .unwrap_err()
        .to_string();

    // Assert: root-target diagnostic is emitted instead of an empty target name error.
    assert!(err.contains("root target requires ':name'"));
}

#[test]
fn action_kind_extract_archive_skips_sandbox() {
    // Arrange: an `ExtractArchive` action referencing a declared file artifact.
    let action = ActionKind::ExtractArchive {
        archive: ArtifactId::Source {
            repo: RepoId::root(),
            path: "bundle.tar.gz".to_string(),
            package: String::new(),
        },
        strip_prefix: String::new(),
        format: None,
        output_idx: 0,
    };

    // Act: query whether executing the archive extraction needs a temporary sandbox directory.
    let needs_sandbox = action.needs_sandbox();

    // Assert: streaming archive extraction does not allocate an execution sandbox.
    assert!(!needs_sandbox);
}

#[test]
#[cfg(unix)]
fn infer_current_package_symlinked_root_and_dot_segments_normalizes() {
    // Arrange: a real repo directory, a symlinked alias, and nested package directory.
    let dir = tempdir().unwrap();
    let real_root = dir.path().join("real");
    let link_root = dir.path().join("link");
    fs::create_dir_all(real_root.join("pkg/sub")).unwrap();
    symlink(&real_root, &link_root).unwrap();
    let canon_cwd = real_root.join("pkg/sub").canonicalize().unwrap();

    // Act: infer package with an uncanonicalized root, a `.` segment, and a `..` segment.
    let from_link = infer_current_package(&link_root, &canon_cwd);
    let from_dot = infer_current_package(&real_root, &real_root.join("pkg/./sub"));
    let from_parent = infer_current_package(&real_root, &real_root.join("pkg/../other"));

    // Assert: symlinked root resolves the package, `.` collapses, and `..` falls back safely.
    assert_eq!(from_link, "pkg/sub");
    assert_eq!(from_dot, "pkg/sub");
    assert_eq!(from_parent, "");
}

#[test]
fn cmd_args_render_args_nested_absolute_suffix_concatenates_inner_then_outer() {
    // Arrange: nested cmd_args with inner `.a` and outer `.b` absolute suffixes.
    let inner = CmdArgsSpec {
        parts: vec![CmdArgPart::Artifact(ArtifactId::Source {
            repo: RepoId::root(),
            path: "pkg/tool.sh".to_string(),
            package: "pkg".to_string(),
        })],
        absolute_suffix: Some(".a".to_string()),
        ..CmdArgsSpec::default()
    };
    let outer = CmdArgsSpec {
        parts: vec![CmdArgPart::Nested(inner)],
        absolute_suffix: Some(".b".to_string()),
        ..CmdArgsSpec::default()
    };

    // Act: render the outer command args spec.
    let rendered = outer
        .render_args(Some(Path::new("/exec")), &|_| None)
        .unwrap();

    // Assert: outer suffix composes after inner suffix instead of being discarded.
    assert_eq!(rendered, vec!["pkg/tool.sh.a.b"]);
}

#[test]
fn action_failure_display_indented_output_preserves_leading_spaces() {
    // Arrange: an ActionFailure with indented diagnostics and trailing newlines.
    let failure = ActionFailure {
        target: "//pkg:bin".to_string(),
        category: "Compile".to_string(),
        identifier: "main".to_string(),
        command: vec!["cc".to_string()],
        exit_code: 1,
        stdout: "  out\n".to_string(),
        stderr: "    ^\n".to_string(),
        duration_ms: 5,
    };

    // Act: format the failure via Display.
    let text = failure.to_string();

    // Assert: leading indentation is preserved while trailing newlines are trimmed.
    assert!(text.ends_with("stderr:\n    ^\nstdout:\n  out"), "{text}");
}
