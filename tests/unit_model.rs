use super::Artifact;
use super::Key;
use super::TargetBuildValue;
use super::TestOutcome;
use super::TestVerdict;
use super::Value;

#[test]
fn key_encode_decode_round_trip_preserves_all_variants() {
    // Arrange: representative keys covering every variant.
    let keys = vec![
        Key::SourceFile {
            path: "src/a.txt".to_string(),
        },
        Key::PackageDir {
            package: "pkg/sub".to_string(),
        },
        Key::RepoPackages,
        Key::BzlModule {
            path: "rules/defs.bzl".to_string(),
        },
        Key::BuildPackage {
            package: "pkg".to_string(),
        },
        Key::TargetDecl {
            label: "//pkg:app".to_string(),
        },
        Key::TargetBuild {
            label: "//pkg:app".to_string(),
        },
        Key::TargetSubtarget {
            label: "//pkg:app".to_string(),
            subtarget: "a.txt".to_string(),
        },
        Key::MapDiscover {
            label: "//:fl3".to_string(),
            map_name: "cases".to_string(),
        },
        Key::MapItem {
            label: "//:fl3".to_string(),
            map_name: "cases".to_string(),
            item_id: "tst1".to_string(),
        },
    ];

    // Act: encode and decode each key.
    let decoded: Vec<Option<Key>> = keys.iter().map(|k| Key::decode(&k.encode())).collect();

    // Assert: every decoded key matches the original.
    for (expected, actual) in keys.iter().zip(decoded.iter()) {
        assert_eq!(actual.as_ref(), Some(expected));
    }
}

#[test]
fn semantic_eq_different_run_metadata_returns_true() {
    // Arrange: two identical test verdicts originating from different runs and durations.
    let first = Value::MapItem(TestVerdict {
        id: "tst1".to_string(),
        outcome: TestOutcome::Pass,
        input_digest: "abc".to_string(),
        diagnostics: String::new(),
        stdout: "ok".to_string(),
        stderr: String::new(),
        duration_ms: 12,
        origin_run_id: 1,
    });
    let second = Value::MapItem(TestVerdict {
        id: "tst1".to_string(),
        outcome: TestOutcome::Pass,
        input_digest: "abc".to_string(),
        diagnostics: String::new(),
        stdout: "ok".to_string(),
        stderr: String::new(),
        duration_ms: 99,
        origin_run_id: 5,
    });

    // Act: compare by semantic equality.
    let equal = first.semantic_eq(&second);

    // Assert: metadata differences do not break semantic equality.
    assert!(equal);
}

#[test]
fn semantic_eq_different_isolation_only_returns_true() {
    // Arrange: two target builds differing only in isolation label.
    let first = Value::TargetBuild(TargetBuildValue {
        label: "//:app".to_string(),
        is_test: false,
        outputs: Vec::new(),
        subtargets: Default::default(),
        run_executable: None,
        map_name: None,
        action_digest: Some("d1".to_string()),
        isolation: Some("staged_local".to_string()),
    });
    let second = Value::TargetBuild(TargetBuildValue {
        label: "//:app".to_string(),
        is_test: false,
        outputs: Vec::new(),
        subtargets: Default::default(),
        run_executable: None,
        map_name: None,
        action_digest: Some("d1".to_string()),
        isolation: Some("other".to_string()),
    });

    // Act: compare by semantic equality.
    let equal = first.semantic_eq(&second);

    // Assert: observable build outputs match.
    assert!(equal);
}

#[test]
fn semantic_eq_target_subtarget_ignores_producer_key_and_detects_content_change() {
    // Arrange: two subtarget values matching in bytes/mode, and a third with a different digest.
    let base = Artifact {
        rel_path: "a.txt".to_string(),
        sha256: "aaa".to_string(),
        size: 3,
        executable: false,
        producer_key: "p1".to_string(),
    };
    let same_other_producer = Value::TargetSubtarget {
        artifacts: vec![Artifact {
            producer_key: "p2".to_string(),
            ..base.clone()
        }],
    };
    let changed_digest = Value::TargetSubtarget {
        artifacts: vec![Artifact {
            sha256: "bbb".to_string(),
            ..base.clone()
        }],
    };
    let first = Value::TargetSubtarget {
        artifacts: vec![base],
    };

    // Act: round-trip through JSON and compare observable semantics across both pairs.
    let decoded: Value = serde_json::from_str(&serde_json::to_string(&first).unwrap()).unwrap();
    let equal_other_producer = decoded.semantic_eq(&same_other_producer);
    let equal_changed_digest = decoded.semantic_eq(&changed_digest);

    // Assert: tagged JSON serialization round-trips, producer key ignores drift, digest change differs.
    assert_eq!(decoded, first);
    assert!(equal_other_producer);
    assert!(!equal_changed_digest);
}
