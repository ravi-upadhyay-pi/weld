use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_json::json;

use crate::config::PlatformSpec;
use crate::exec::canonical_cmd_args;
use crate::exec::local::run_subprocess;
use crate::fs_util::sha256_bytes;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::MapSpec;
use crate::model::TSetNode;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::TestVerdict;

/// Discovery manifest JSON written by a `ctx.actions.map` discovery tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverManifest {
    pub cases: Vec<TestCaseSpec>,
}

/// Request JSON passed to a map runner tool via `WELD_REQUEST`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRequest {
    pub cases: Vec<BatchRequestCase>,
}

/// Single item entry inside a `BatchRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRequestCase {
    pub id: String,
    pub fingerprint: String,
}

/// Report JSON emitted by a map runner tool at `WELD_REPORT`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchReport {
    pub results: Vec<BatchReportEntry>,
}

/// Single item outcome inside a `BatchReport`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchReportEntry {
    pub id: String,
    pub outcome: TestOutcome,
    #[serde(default)]
    pub diagnostics: String,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub duration_ms: u64,
}

/// Runs a map discovery command and validates its emitted `WELD_MANIFEST`.
pub fn run_discover(
    exec_root: &Path,
    tmp_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    known_inputs: &BTreeSet<String>,
) -> Result<(BTreeMap<String, TestCaseSpec>, String)> {
    fs::create_dir_all(tmp_dir)?;
    let manifest_path = tmp_dir.join("manifest.json");
    let mut full_env = env.clone();
    full_env.insert(
        "WELD_MANIFEST".to_string(),
        manifest_path.to_string_lossy().to_string(),
    );
    let output = run_subprocess(exec_root, tmp_dir, argv, &full_env, exec_root)?;
    if output.exit_code != 0 {
        bail!(
            "discover tool failed (exit {}): {}",
            output.exit_code,
            output.stderr.trim()
        );
    }
    let manifest_bytes =
        fs::read(&manifest_path).context("discover tool did not write WELD_MANIFEST file")?;
    let manifest: DiscoverManifest =
        serde_json::from_slice(&manifest_bytes).context("discover manifest is invalid JSON")?;
    let cases = validate_manifest(manifest, known_inputs)?;
    Ok((cases, sha256_bytes(&manifest_bytes)))
}

/// Runs a map batch executor for `batch` and validates its emitted `WELD_REPORT`.
pub fn run_test_batch(
    exec_root: &Path,
    tmp_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    batch: &[TestCaseSpec],
) -> Result<BTreeMap<String, BatchReportEntry>> {
    fs::create_dir_all(tmp_dir)?;
    let request_path = tmp_dir.join("request.json");
    let report_path = tmp_dir.join("report.json");
    let request = BatchRequest {
        cases: batch
            .iter()
            .map(|case| BatchRequestCase {
                id: case.id.clone(),
                fingerprint: case.fingerprint.clone(),
            })
            .collect(),
    };
    fs::write(&request_path, serde_json::to_vec(&request)?)?;
    let mut full_env = env.clone();
    full_env.insert(
        "WELD_REQUEST".to_string(),
        request_path.to_string_lossy().to_string(),
    );
    full_env.insert(
        "WELD_REPORT".to_string(),
        report_path.to_string_lossy().to_string(),
    );
    let output = run_subprocess(exec_root, tmp_dir, argv, &full_env, exec_root)?;
    if output.exit_code != 0 && output.exit_code != 1 {
        bail!(
            "test runner exited with unexpected status {}: {}",
            output.exit_code,
            output.stderr.trim()
        );
    }
    let report_bytes = fs::read(&report_path).with_context(|| {
        format!(
            "test runner exited {} without writing WELD_REPORT: {}",
            output.exit_code,
            output.stderr.trim()
        )
    })?;
    let report: BatchReport =
        serde_json::from_slice(&report_bytes).context("test runner report is invalid JSON")?;
    let expected_ids: BTreeSet<String> = batch.iter().map(|case| case.id.clone()).collect();
    let results = validate_batch_report(report, &expected_ids)?;
    let any_fail = results
        .values()
        .any(|entry| entry.outcome == TestOutcome::Fail);
    // Runners may exit 0 with failures in the report; exit 1 with all-pass is a protocol error.
    if output.exit_code == 1 && !any_fail {
        bail!("test runner exited 1 despite all-pass report");
    }
    Ok(results)
}

/// Validates unique non-empty case IDs and ensures every declared case input exists in `known_inputs`.
pub fn validate_manifest(
    manifest: DiscoverManifest,
    known_inputs: &BTreeSet<String>,
) -> Result<BTreeMap<String, TestCaseSpec>> {
    let mut cases = BTreeMap::new();
    for case in manifest.cases {
        if case.id.is_empty() {
            bail!("invalid empty discovered test case id");
        }
        if cases.contains_key(&case.id) {
            bail!("duplicate discovered test case id '{}'", case.id);
        }
        for input in &case.inputs {
            if !known_inputs.contains(input) {
                bail!(
                    "discovered case '{}' references undeclared input '{input}'",
                    case.id
                );
            }
        }
        cases.insert(case.id.clone(), case);
    }
    Ok(cases)
}

/// Validates a batch report strictly against the exact requested case ID set.
pub fn validate_batch_report(
    report: BatchReport,
    expected_ids: &BTreeSet<String>,
) -> Result<BTreeMap<String, BatchReportEntry>> {
    let mut results = BTreeMap::new();
    for entry in report.results {
        if !expected_ids.contains(&entry.id) {
            bail!("test runner returned unexpected case id '{}'", entry.id);
        }
        if results.contains_key(&entry.id) {
            bail!("test runner returned duplicate case id '{}'", entry.id);
        }
        results.insert(entry.id.clone(), entry);
    }
    let missing: Vec<&str> = expected_ids
        .iter()
        .filter(|id| !results.contains_key(id.as_str()))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        bail!(
            "test runner report missing requested case(s): {}",
            missing.join(", ")
        );
    }
    Ok(results)
}

/// Converts a validated batch report entry into a persisted `TestVerdict`.
pub fn verdict_from_batch_entry(
    entry: BatchReportEntry,
    input_digest: String,
    origin_run_id: u64,
) -> TestVerdict {
    TestVerdict {
        id: entry.id,
        outcome: entry.outcome,
        input_digest,
        diagnostics: entry.diagnostics,
        stdout: entry.stdout,
        stderr: entry.stderr,
        duration_ms: entry.duration_ms,
        origin_run_id,
    }
}

/// Precomputed case-invariant digest state shared across all cases of one mapped test execution.
pub struct PreparedMapDigest<'a> {
    map_name: &'a str,
    run_cmd: JsonValue,
    env: BTreeMap<&'a str, JsonValue>,
    uncovered_inputs: BTreeMap<String, JsonValue>,
    platform: &'a PlatformSpec,
    by_path: BTreeMap<String, &'a ArtifactValue>,
}

impl<'a> PreparedMapDigest<'a> {
    /// Precomputes the case-invariant fields and input lookup map for `spec`.
    pub fn new(
        spec: &'a MapSpec,
        inputs: &'a BTreeMap<ArtifactId, ArtifactValue>,
        platform: &'a PlatformSpec,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Result<Self> {
        let covered: BTreeSet<&ArtifactId> = spec.fingerprint_covered_inputs.iter().collect();
        for id in &spec.inputs {
            if !covered.contains(id) && !inputs.contains_key(id) {
                bail!(
                    "uncovered map input '{}' missing from staged inputs",
                    id.canonical_rel_path()
                );
            }
        }
        let uncovered_inputs: BTreeMap<String, JsonValue> = inputs
            .iter()
            .filter(|(id, _)| !covered.contains(id))
            .map(|(id, val)| (id.canonical_rel_path(), val.digest_summary()))
            .collect();
        let by_path: BTreeMap<String, &'a ArtifactValue> = inputs
            .iter()
            .map(|(id, val)| (id.canonical_rel_path(), val))
            .collect();
        let env: BTreeMap<&'a str, JsonValue> = spec
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), canonical_cmd_args(v, resolve_tset)))
            .collect();
        Ok(Self {
            map_name: &spec.map_name,
            run_cmd: canonical_cmd_args(&spec.run_cmd, resolve_tset),
            env,
            uncovered_inputs,
            platform,
            by_path,
        })
    }

    /// Computes the independent cache digest for one discovered map item.
    pub fn compute_case_digest(&self, case: &TestCaseSpec) -> Result<String> {
        let mut sorted_case_inputs = case.inputs.clone();
        sorted_case_inputs.sort();
        sorted_case_inputs.dedup();
        let mut case_inputs = Vec::with_capacity(sorted_case_inputs.len());
        for rel in &sorted_case_inputs {
            let Some(val) = self.by_path.get(rel) else {
                bail!(
                    "case '{}' input '{rel}' missing from staged inputs",
                    case.id
                );
            };
            case_inputs.push((rel.as_str(), val.digest_summary()));
        }
        let payload = json!({
            "map_name": self.map_name,
            "run_cmd": self.run_cmd,
            "env": self.env,
            "case_id": case.id,
            "fingerprint": case.fingerprint,
            "case_inputs": case_inputs,
            "uncovered_inputs": self.uncovered_inputs,
            "platform": self.platform,
        });
        Ok(sha256_bytes(&serde_json::to_vec(&payload)?))
    }
}

/// Computes the independent cache digest for one discovered map item.
/// Inputs listed in `spec.fingerprint_covered_inputs` are omitted unless referenced directly by `case.inputs`.
pub fn compute_map_item_digest(
    spec: &MapSpec,
    case: &TestCaseSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    platform: &PlatformSpec,
) -> Result<String> {
    compute_map_item_digest_with_tsets(spec, case, inputs, platform, &|_| None)
}

/// Computes the cache digest for one discovered map item, lazily expanding `TSetProjection` nodes.
pub fn compute_map_item_digest_with_tsets(
    spec: &MapSpec,
    case: &TestCaseSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    platform: &PlatformSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<String> {
    PreparedMapDigest::new(spec, inputs, platform, resolve_tset)?.compute_case_digest(case)
}
