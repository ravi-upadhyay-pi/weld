use std::collections::BTreeSet;

use super::BatchReport;
use super::BatchReportEntry;
use super::DiscoverManifest;
use super::StagedInput;
use super::validate_batch_report;
use super::validate_manifest;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;

#[test]
fn validate_batch_report_missing_or_unexpected_case_returns_error() {
    // Arrange: expected two cases, report drops one and adds an unexpected ID.
    let expected: BTreeSet<String> = ["tst1", "tst2"].iter().map(|s| s.to_string()).collect();
    let report = BatchReport {
        results: vec![
            BatchReportEntry {
                id: "tst1".to_string(),
                outcome: TestOutcome::Pass,
                diagnostics: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1,
            },
            BatchReportEntry {
                id: "ghost".to_string(),
                outcome: TestOutcome::Pass,
                diagnostics: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1,
            },
        ],
    };

    // Act: validate the report.
    let result = validate_batch_report(report, &expected);

    // Assert: malformed report is rejected without partial acceptance.
    assert!(result.is_err());
}

#[test]
fn validate_manifest_undeclared_input_returns_error() {
    // Arrange: manifest referencing an input not declared on the target.
    let srcs = vec![StagedInput {
        ref_keys: vec!["a.txt".to_string()],
        staged_rel: "in/a.txt".to_string(),
        sha256: "abc".to_string(),
        executable: false,
        source_bytes: Vec::new(),
    }];
    let manifest = DiscoverManifest {
        cases: vec![TestCaseSpec {
            id: "tst1".to_string(),
            fingerprint: "fp1".to_string(),
            inputs: vec!["missing.txt".to_string()],
        }],
    };

    // Act: validate discovery manifest.
    let result = validate_manifest(manifest, &srcs);

    // Assert: undeclared input is rejected.
    assert!(result.is_err());
}

#[test]
fn validate_batch_report_mixed_pass_and_fail_exact_ids_succeeds() {
    // Arrange: complete report containing one pass and one failure.
    let expected: BTreeSet<String> = ["tst1", "tst2"].iter().map(|s| s.to_string()).collect();
    let report = BatchReport {
        results: vec![
            BatchReportEntry {
                id: "tst1".to_string(),
                outcome: TestOutcome::Fail,
                diagnostics: "assertion failed".to_string(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 2,
            },
            BatchReportEntry {
                id: "tst2".to_string(),
                outcome: TestOutcome::Pass,
                diagnostics: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1,
            },
        ],
    };

    // Act: validate the mixed report.
    let parsed = validate_batch_report(report, &expected).unwrap();

    // Assert: both cases are preserved cleanly by ID.
    assert_eq!(parsed["tst1"].outcome, TestOutcome::Fail);
    assert_eq!(parsed["tst2"].outcome, TestOutcome::Pass);
}

#[test]
fn compute_action_digest_reordered_srcs_changes_digest() {
    // Arrange: same two inputs in reversed declaration order with $(SRCS).
    let a = StagedInput {
        ref_keys: vec!["a.txt".to_string()],
        staged_rel: "in/a.txt".to_string(),
        sha256: "111".to_string(),
        executable: false,
        source_bytes: Vec::new(),
    };
    let b = StagedInput {
        ref_keys: vec!["b.txt".to_string()],
        staged_rel: "in/b.txt".to_string(),
        sha256: "222".to_string(),
        executable: false,
        source_bytes: Vec::new(),
    };
    let argv = vec!["tool".to_string(), "$(SRCS)".to_string()];
    let env = Default::default();
    let scratch_root = std::path::Path::new(".");
    let outs = ["out.txt".to_string()];
    let ab = [a.clone(), b.clone()];
    let ba = [b, a];
    let cmd_ab = super::StagedCommand {
        scratch_root,
        package: "",
        argv: &argv,
        srcs: &ab,
        deps: &[],
        env: &env,
    };
    let cmd_ba = super::StagedCommand {
        scratch_root,
        package: "",
        argv: &argv,
        srcs: &ba,
        deps: &[],
        env: &env,
    };

    // Act: compute action digests for [a, b] vs [b, a].
    let d1 = super::compute_action_digest("//:app", &cmd_ab, &outs, false, None).unwrap();
    let d2 = super::compute_action_digest("//:app", &cmd_ba, &outs, false, None).unwrap();

    // Assert: declaration order affects the digest.
    assert_ne!(d1, d2);
}
