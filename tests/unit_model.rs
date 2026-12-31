use std::collections::BTreeMap;

use crate::config::ConfigId;
use crate::fs_util::short_hash;
use crate::model::ActionResultValue;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::Digest;
use crate::model::Key;
use crate::model::ProviderMap;
use crate::model::RepoId;
use crate::model::TSetNode;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::TraversalOrder;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::Visibility;

fn sample_configured(repo: &str, pkg: &str, name: &str, cfg: &str) -> ConfiguredLabel {
    ConfiguredLabel {
        target: CanonicalLabel::new(RepoId::parse(repo).unwrap(), pkg, name).unwrap(),
        config: ConfigId(cfg.to_string()),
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

    // Assert: every decoded key matches the original and exposes its expected kind tag.
    assert_eq!(decoded, keys);
    assert_eq!(keys[0].kind(), "source_file");
    assert_eq!(keys[13].kind(), "dynamic_plan");
}

#[test]
fn artifact_id_canonical_rel_path_separates_source_ext_declared_and_projected() {
    // Arrange: root source, external source, declared artifact, and projected sub-artifact.
    let root_src = ArtifactId::Source {
        repo: RepoId::root(),
        path: "src/main.rs".to_string(),
    };
    let ext_src = ArtifactId::Source {
        repo: RepoId::parse("dep").unwrap(),
        path: "lib.rs".to_string(),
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
    let left = TreeManifest::from_entries(vec![first_entry.clone(), second_entry.clone()]);
    let right = TreeManifest::from_entries(vec![second_entry, first_entry]);

    // Assert: sorted entries, tree digest, and aggregate byte size are identical.
    assert_eq!(left, right);
    assert_eq!(left.entries[0].rel_path, "a.txt");
    assert_eq!(left.tree_digest.size_bytes, 7);
}

#[test]
fn visibility_is_visible_to_respects_package_patterns_and_repo_bounds() {
    // Arrange: owner in root `//libs:core` and callers in same pkg, child pkg, and external repo.
    let owner = CanonicalLabel::new(RepoId::root(), "libs", "core").unwrap();
    let same_pkg = CanonicalLabel::new(RepoId::root(), "libs", "other").unwrap();
    let child_pkg = CanonicalLabel::new(RepoId::root(), "libs/sub", "app").unwrap();
    let ext_repo = CanonicalLabel::new(RepoId::parse("ext").unwrap(), "libs/sub", "app").unwrap();
    let subtree_vis = Visibility::Patterns(vec!["//libs/...".to_string()]);

    // Act & Assert: evaluate Private, Public, and subtree pattern visibility.
    assert!(Visibility::Private.is_visible_to(&same_pkg, &owner));
    assert!(!Visibility::Private.is_visible_to(&child_pkg, &owner));
    assert!(Visibility::Public.is_visible_to(&ext_repo, &owner));
    assert!(subtree_vis.is_visible_to(&child_pkg, &owner));
    assert!(!subtree_vis.is_visible_to(&ext_repo, &owner));
}

#[test]
fn tset_traverse_diamond_deduplicates_across_orders() {
    // Arrange: diamond DAG where `root -> [left, right]` and both share `leaf`.
    let leaf = TSetNode {
        id: "leaf".to_string(),
        value: None,
        children: Vec::new(),
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
    };
    let make_mid = |id: &str| TSetNode {
        id: id.to_string(),
        value: None,
        children: vec![leaf.clone()],
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
    };
    let root = TSetNode {
        id: "root".to_string(),
        value: None,
        children: vec![make_mid("left"), make_mid("right")],
        args_projections: BTreeMap::new(),
        json_projections: BTreeMap::new(),
    };

    // Act: traverse in all four orders.
    let ids = |order| -> Vec<String> {
        root.traverse(order)
            .into_iter()
            .map(|n| n.id.clone())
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
    });
    let action_b = Value::ActionExec(ActionResultValue {
        action_digest: "d2".to_string(),
        outputs,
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
