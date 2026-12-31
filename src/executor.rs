use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;
use tempfile::tempdir_in;

use crate::cas::Cas;
use crate::cas::sha256_hex;
use crate::label::LabelRef;
use crate::label::TargetLabel;
use crate::label::normalize_rel_path;
use crate::model::Artifact;
use crate::model::FileObservation;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::TestVerdict;

/// Staged input metadata prepared for one action or test invocation.
#[derive(Debug, Clone)]
pub struct StagedInput {
    pub ref_keys: Vec<String>,
    pub staged_rel: String,
    pub sha256: String,
    pub executable: bool,
    pub source_bytes: Vec<u8>,
}

/// Captured result of running a `genrule` action.
pub struct ActionExecResult {
    pub outputs: Vec<Artifact>,
    pub isolation: &'static str,
}

/// Captured result of running a single `test_rule`.
pub struct SingleTestResult {
    pub outcome: TestOutcome,
    pub diagnostics: String,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

/// Discovery manifest JSON written by `mapped_test_rule` discovery tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverManifest {
    pub cases: Vec<TestCaseSpec>,
}

/// Request JSON passed to `mapped_test_rule` runner tool via `WELD_REQUEST`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRequest {
    pub cases: Vec<BatchRequestCase>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRequestCase {
    pub id: String,
    pub fingerprint: String,
}

/// Report JSON emitted by `mapped_test_rule` runner tool at `WELD_REPORT`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchReport {
    pub results: Vec<BatchReportEntry>,
}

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

/// Executes a `genrule` with clean env, copy-staged inputs, and CAS-stored outputs.
#[allow(clippy::too_many_arguments)]
pub fn run_genrule(
    scratch_root: &Path,
    cas: &Cas,
    producer_key: &str,
    package: &str,
    cmd: &[String],
    srcs: &[StagedInput],
    dep_inputs: &[StagedInput],
    outs: &[String],
    env: &BTreeMap<String, String>,
    executable: bool,
) -> Result<ActionExecResult> {
    fs::create_dir_all(scratch_root)?;
    let scratch = tempdir_in(scratch_root)?;
    let out_dir = scratch.path().join("out");
    let tmp_dir = scratch.path().join("tmp");
    fs::create_dir_all(&out_dir)?;
    fs::create_dir_all(&tmp_dir)?;
    let all_inputs = stage_inputs(scratch.path(), srcs, dep_inputs)?;
    let expanded = expand_argv(
        cmd,
        package,
        srcs,
        &all_inputs,
        outs,
        &BTreeMap::new(),
    )?;
    if expanded.is_empty() {
        bail!("genrule command expanded to empty argv");
    }
    let program = resolve_program_path(scratch.path(), &expanded[0], &all_inputs)?;
    let mut process = Command::new(&program);
    process
        .args(&expanded[1..])
        .current_dir(scratch.path())
        .env_clear()
        .env("TMPDIR", &tmp_dir)
        .stdin(Stdio::null());
    for (key, value) in env {
        process.env(key, value);
    }
    let output = process
        .output()
        .with_context(|| format!("spawn tool '{}'", program.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "action '{}' failed (status {}): {}{}",
            expanded[0],
            output.status,
            stderr.trim(),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                ""
            }
        );
    }
    let out_root_canon = out_dir.canonicalize()?;
    let mut artifacts = Vec::with_capacity(outs.len());
    for rel_out in outs {
        let norm_out = normalize_rel_path(rel_out)?;
        let out_path = out_dir.join(&norm_out);
        let meta = fs::symlink_metadata(&out_path)
            .with_context(|| format!("missing declared output '{norm_out}'"))?;
        if meta.file_type().is_symlink() {
            let target = out_path.canonicalize()?;
            if !target.starts_with(&out_root_canon) {
                bail!("output symlink '{norm_out}' escapes output directory");
            }
        }
        if !out_path.is_file() {
            bail!("declared output '{norm_out}' is not a regular file");
        }
        let bytes = fs::read(&out_path)?;
        let (sha256, size) = cas.put_bytes(&bytes)?;
        let is_exec = executable || (fs::metadata(&out_path)?.permissions().mode() & 0o111) != 0;
        artifacts.push(Artifact {
            rel_path: norm_out,
            sha256,
            size,
            executable: is_exec,
            producer_key: producer_key.to_string(),
        });
    }
    Ok(ActionExecResult {
        outputs: artifacts,
        isolation: "staged_local",
    })
}

/// Executes a single `test_rule` binary directly with clean env and copy-staged inputs.
pub fn run_single_test(
    scratch_root: &Path,
    package: &str,
    tool: &str,
    args: &[String],
    srcs: &[StagedInput],
    dep_inputs: &[StagedInput],
    env: &BTreeMap<String, String>,
) -> Result<SingleTestResult> {
    fs::create_dir_all(scratch_root)?;
    let scratch = tempdir_in(scratch_root)?;
    let tmp_dir = scratch.path().join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    let all_inputs = stage_inputs(scratch.path(), srcs, dep_inputs)?;
    let mut raw_argv = Vec::with_capacity(args.len() + 1);
    raw_argv.push(tool.to_string());
    raw_argv.extend(args.iter().cloned());
    let expanded = expand_argv(&raw_argv, package, srcs, &all_inputs, &[], &BTreeMap::new())?;
    let program = resolve_program_path(scratch.path(), &expanded[0], &all_inputs)?;
    let start = Instant::now();
    let mut process = Command::new(&program);
    process
        .args(&expanded[1..])
        .current_dir(scratch.path())
        .env_clear()
        .env("TMPDIR", &tmp_dir)
        .stdin(Stdio::null());
    for (key, value) in env {
        process.env(key, value);
    }
    let output = process
        .output()
        .with_context(|| format!("spawn test tool '{}'", program.display()))?;
    let duration_ms = start.elapsed().as_millis() as u64;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let (outcome, diagnostics) = if output.status.success() {
        (TestOutcome::Pass, String::new())
    } else {
        (
            TestOutcome::Fail,
            format!("exited with status {}", output.status),
        )
    };
    Ok(SingleTestResult {
        outcome,
        diagnostics,
        stdout,
        stderr,
        duration_ms,
    })
}

/// Runs a `mapped_test_rule` discovery tool and validates its emitted `WELD_MANIFEST`.
pub fn run_discover(
    scratch_root: &Path,
    package: &str,
    tool: &str,
    args: &[String],
    srcs: &[StagedInput],
    dep_inputs: &[StagedInput],
    env: &BTreeMap<String, String>,
) -> Result<(BTreeMap<String, TestCaseSpec>, String)> {
    fs::create_dir_all(scratch_root)?;
    let scratch = tempdir_in(scratch_root)?;
    let out_dir = scratch.path().join("out");
    let tmp_dir = scratch.path().join("tmp");
    fs::create_dir_all(&out_dir)?;
    fs::create_dir_all(&tmp_dir)?;
    let manifest_path = out_dir.join("manifest.json");
    let all_inputs = stage_inputs(scratch.path(), srcs, dep_inputs)?;
    let mut macros = BTreeMap::new();
    macros.insert("MANIFEST".to_string(), "out/manifest.json".to_string());
    let mut raw_argv = Vec::with_capacity(args.len() + 1);
    raw_argv.push(tool.to_string());
    raw_argv.extend(args.iter().cloned());
    let expanded = expand_argv(&raw_argv, package, srcs, &all_inputs, &[], &macros)?;
    let program = resolve_program_path(scratch.path(), &expanded[0], &all_inputs)?;
    let mut process = Command::new(&program);
    process
        .args(&expanded[1..])
        .current_dir(scratch.path())
        .env_clear()
        .env("TMPDIR", &tmp_dir)
        .env("WELD_MANIFEST", &manifest_path)
        .stdin(Stdio::null());
    for (key, value) in env {
        process.env(key, value);
    }
    let output = process
        .output()
        .with_context(|| format!("spawn discover tool '{}'", program.display()))?;
    if !output.status.success() {
        bail!(
            "discover tool '{}' failed (status {}): {}",
            expanded[0],
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let manifest_bytes = fs::read(&manifest_path)
        .with_context(|| "discover tool did not write WELD_MANIFEST file")?;
    let manifest: DiscoverManifest = serde_json::from_slice(&manifest_bytes)
        .with_context(|| "discover manifest is invalid JSON")?;
    let cases = validate_manifest(manifest, srcs)?;
    Ok((cases, sha256_hex(&manifest_bytes)))
}

/// Runs a `mapped_test_rule` executor for a requested batch of cases and validates `WELD_REPORT`.
#[allow(clippy::too_many_arguments)]
pub fn run_test_batch(
    scratch_root: &Path,
    package: &str,
    tool: &str,
    args: &[String],
    srcs: &[StagedInput],
    dep_inputs: &[StagedInput],
    env: &BTreeMap<String, String>,
    batch: &[TestCaseSpec],
) -> Result<BTreeMap<String, BatchReportEntry>> {
    fs::create_dir_all(scratch_root)?;
    let scratch = tempdir_in(scratch_root)?;
    let out_dir = scratch.path().join("out");
    let tmp_dir = scratch.path().join("tmp");
    fs::create_dir_all(&out_dir)?;
    fs::create_dir_all(&tmp_dir)?;
    let request_path = scratch.path().join("request.json");
    let report_path = out_dir.join("report.json");
    let request = BatchRequest {
        cases: batch
            .iter()
            .map(|c| BatchRequestCase {
                id: c.id.clone(),
                fingerprint: c.fingerprint.clone(),
            })
            .collect(),
    };
    fs::write(&request_path, serde_json::to_vec(&request)?)?;
    let all_inputs = stage_inputs(scratch.path(), srcs, dep_inputs)?;
    let mut macros = BTreeMap::new();
    macros.insert("REQUEST".to_string(), "request.json".to_string());
    macros.insert("REPORT".to_string(), "out/report.json".to_string());
    let mut raw_argv = Vec::with_capacity(args.len() + 1);
    raw_argv.push(tool.to_string());
    raw_argv.extend(args.iter().cloned());
    let expanded = expand_argv(&raw_argv, package, srcs, &all_inputs, &[], &macros)?;
    let program = resolve_program_path(scratch.path(), &expanded[0], &all_inputs)?;
    let mut process = Command::new(&program);
    process
        .args(&expanded[1..])
        .current_dir(scratch.path())
        .env_clear()
        .env("TMPDIR", &tmp_dir)
        .env("WELD_REQUEST", &request_path)
        .env("WELD_REPORT", &report_path)
        .stdin(Stdio::null());
    for (key, value) in env {
        process.env(key, value);
    }
    let output = process
        .output()
        .with_context(|| format!("spawn test runner '{}'", program.display()))?;
    let exit_code = output
        .status
        .code()
        .ok_or_else(|| anyhow::anyhow!("test runner terminated by signal"))?;
    if exit_code != 0 && exit_code != 1 {
        bail!(
            "test runner exited with unexpected status {exit_code}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let report_bytes = fs::read(&report_path).with_context(|| {
        format!(
            "test runner exited with status {exit_code} without writing WELD_REPORT: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })?;
    let report: BatchReport = serde_json::from_slice(&report_bytes)
        .with_context(|| "test runner report is invalid JSON")?;
    let expected_ids: BTreeSet<String> = batch.iter().map(|c| c.id.clone()).collect();
    let results = validate_batch_report(report, &expected_ids)?;
    let any_fail = results.values().any(|entry| entry.outcome == TestOutcome::Fail);
    // Runners may exit 0 when emitting a complete structured report containing failures,
    // while exit 1 without any failed case or any exit code outside {0, 1} is a protocol error.
    if exit_code == 1 && !any_fail {
        bail!("test runner exited 1 despite all-pass report");
    }
    Ok(results)
}

/// Computes a stable semantic fingerprint for an action command, env, and inputs.
#[allow(clippy::too_many_arguments)]
pub fn compute_action_digest(
    label: &str,
    argv: &[String],
    env: &BTreeMap<String, String>,
    srcs: &[StagedInput],
    dep_inputs: &[StagedInput],
    outs: &[String],
    executable: bool,
    host_tool_obs: Option<&FileObservation>,
) -> Result<String> {
    let mut payload = serde_json::json!({
        "label": label,
        "argv": argv,
        "env": env,
        "outs": outs,
        "executable": executable,
        "srcs": summarize_inputs(srcs),
        "deps": summarize_inputs(dep_inputs),
    });
    if let Some(first) = argv.first()
        && is_abs_host_path(unwrap_location_ref(first))
    {
        let obs = host_tool_obs
            .ok_or_else(|| anyhow::anyhow!("missing observation for host tool '{first}'"))?;
        payload["host_tool"] = serde_json::to_value(obs)?;
    }
    Ok(sha256_hex(&serde_json::to_vec(&payload)?))
}

/// Computes the independent logical cache digest for one `mapped_test_rule` case.
/// Declared `srcs` are hashed unless explicitly listed in `fingerprint_covered_srcs`.
#[allow(clippy::too_many_arguments)]
pub fn compute_map_item_digest(
    label: &str,
    run_tool: &str,
    run_args: &[String],
    env: &BTreeMap<String, String>,
    case: &TestCaseSpec,
    srcs: &[StagedInput],
    fingerprint_covered_srcs: &[String],
    dep_inputs: &[StagedInput],
    host_tool_obs: Option<&FileObservation>,
) -> Result<String> {
    let mut case_input_hashes: Vec<(&str, &str, bool)> = Vec::with_capacity(case.inputs.len());
    for inp in &case.inputs {
        let matches: Vec<&StagedInput> = srcs
            .iter()
            .filter(|s| s.ref_keys.iter().any(|k| k == inp))
            .collect();
        match matches.as_slice() {
            [single] => case_input_hashes.push((inp.as_str(), single.sha256.as_str(), single.executable)),
            [] => bail!("case '{}' references unknown input '{inp}'", case.id),
            _ => bail!("case '{}' input '{inp}' is ambiguous", case.id),
        }
    }
    let covered_set: BTreeSet<&str> = fingerprint_covered_srcs.iter().map(String::as_str).collect();
    let uncovered_srcs: Vec<(&[String], &str, &str, bool)> = srcs
        .iter()
        .filter(|s| !s.ref_keys.iter().any(|k| covered_set.contains(k.as_str())))
        .map(|s| {
            (
                s.ref_keys.as_slice(),
                s.staged_rel.as_str(),
                s.sha256.as_str(),
                s.executable,
            )
        })
        .collect();
    let unwrapped_tool = unwrap_location_ref(run_tool);
    let mut payload = serde_json::json!({
        "label": label,
        "run_tool": run_tool,
        "run_args": run_args,
        "env": env,
        "case_id": case.id,
        "fingerprint": case.fingerprint,
        "case_inputs": case_input_hashes,
        "uncovered_srcs": uncovered_srcs,
        "deps": summarize_inputs(dep_inputs),
    });
    if is_abs_host_path(unwrapped_tool) {
        let obs = host_tool_obs.ok_or_else(|| {
            anyhow::anyhow!("missing observation for host test tool '{unwrapped_tool}'")
        })?;
        payload["host_tool"] = serde_json::to_value(obs)?;
    } else if !unwrapped_tool.starts_with("//") && !unwrapped_tool.starts_with(':') {
        let matches: Vec<&StagedInput> = srcs
            .iter()
            .filter(|s| s.ref_keys.iter().any(|k| k == unwrapped_tool))
            .collect();
        match matches.as_slice() {
            [single] => {
                payload["src_tool"] = serde_json::json!([single.sha256, single.executable]);
            }
            [] => bail!("run_tool '{unwrapped_tool}' not found in staged sources"),
            _ => bail!("run_tool '{unwrapped_tool}' is ambiguous"),
        }
    }
    Ok(sha256_hex(&serde_json::to_vec(&payload)?))
}

/// Unwraps `$(location <inner>)` to `<inner>`, leaving other strings unchanged.
pub fn unwrap_location_ref(raw: &str) -> &str {
    raw.strip_prefix("$(location ")
        .and_then(|rest| rest.strip_suffix(')'))
        .map(str::trim)
        .unwrap_or(raw)
}

/// Reads and verifies a repo source file against symlinks (including intermediates) before staging.
pub fn load_safe_source_input(
    repo_root: &Path,
    canon_repo_root: &Path,
    rel_path: &str,
    package: &str,
) -> Result<StagedInput> {
    let norm = normalize_rel_path(rel_path)?;
    let mut cursor = repo_root.to_path_buf();
    for part in norm.split('/') {
        cursor.push(part);
        let meta = fs::symlink_metadata(&cursor)
            .with_context(|| format!("missing input '{norm}'"))?;
        if meta.file_type().is_symlink() {
            bail!("symlinks are not supported for input '{norm}'");
        }
    }
    let canon = cursor
        .canonicalize()
        .with_context(|| format!("missing input '{norm}'"))?;
    if !canon.starts_with(canon_repo_root) {
        bail!("input '{norm}' escapes repository root");
    }
    let meta = fs::metadata(&canon)?;
    if !meta.is_file() {
        bail!("input '{norm}' is not a regular file");
    }
    let bytes = fs::read(&canon)?;
    let executable = (meta.permissions().mode() & 0o111) != 0;
    let mut ref_keys = vec![norm.clone()];
    if !package.is_empty()
        && let Some(pkg_rel) = norm.strip_prefix(&format!("{package}/"))
    {
        ref_keys.push(pkg_rel.to_string());
    }
    Ok(StagedInput {
        ref_keys,
        staged_rel: format!("in/{norm}"),
        sha256: sha256_hex(&bytes),
        executable,
        source_bytes: bytes,
    })
}

/// Ensures a finalized `TestVerdict` preserves independent fields.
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

/// Validates a discovery manifest strictly for unique IDs and declared input references.
pub fn validate_manifest(
    manifest: DiscoverManifest,
    srcs: &[StagedInput],
) -> Result<BTreeMap<String, TestCaseSpec>> {
    let mut known_inputs = BTreeSet::new();
    for src in srcs {
        for key in &src.ref_keys {
            known_inputs.insert(key.as_str());
        }
    }
    let mut cases = BTreeMap::new();
    for case in manifest.cases {
        if case.id.is_empty() {
            bail!("invalid empty discovered test case id");
        }
        if cases.contains_key(&case.id) {
            bail!("duplicate discovered test case id '{}'", case.id);
        }
        for inp in &case.inputs {
            if !known_inputs.contains(inp.as_str()) {
                bail!(
                    "discovered case '{}' references undeclared input '{inp}'",
                    case.id
                );
            }
        }
        cases.insert(case.id.clone(), case);
    }
    Ok(cases)
}

/// Validates a batch runner report strictly against the exact requested ID set.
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

fn stage_inputs(
    scratch: &Path,
    srcs: &[StagedInput],
    dep_inputs: &[StagedInput],
) -> Result<Vec<StagedInput>> {
    let mut all = Vec::with_capacity(srcs.len() + dep_inputs.len());
    for inp in srcs.iter().chain(dep_inputs.iter()) {
        let dest = scratch.join(&inp.staged_rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&dest)?;
        file.write_all(&inp.source_bytes)?;
        let mode = if inp.executable { 0o755 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        all.push(inp.clone());
    }
    Ok(all)
}

/// Returns true when `raw` names an absolute host path rather than a `//` target label.
pub fn is_abs_host_path(raw: &str) -> bool {
    raw.starts_with('/') && !raw.starts_with("//")
}

fn resolve_program_path(scratch: &Path, raw: &str, inputs: &[StagedInput]) -> Result<PathBuf> {
    if is_abs_host_path(raw) {
        let path = PathBuf::from(raw);
        if !path.is_file() {
            bail!("declared absolute tool '{raw}' does not exist");
        }
        return Ok(path);
    }
    let matches: Vec<&StagedInput> = inputs
        .iter()
        .filter(|i| i.staged_rel == raw || i.ref_keys.iter().any(|k| k == raw))
        .collect();
    match matches.as_slice() {
        [single] => Ok(scratch.join(&single.staged_rel)),
        [] => bail!("tool '{raw}' not found in declared tools, deps, or srcs (no implicit PATH lookup)"),
        _ => bail!("tool '{raw}' resolves to multiple files; specify a unique subtarget or single-output target"),
    }
}

fn expand_argv(
    argv: &[String],
    package: &str,
    srcs: &[StagedInput],
    all_inputs: &[StagedInput],
    outs: &[String],
    extra_macros: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let src_paths: Vec<String> = srcs.iter().map(|s| s.staged_rel.clone()).collect();
    let out_paths: Vec<String> = outs.iter().map(|o| format!("out/{o}")).collect();
    let mut expanded = Vec::with_capacity(argv.len());
    for raw in argv {
        if raw == "$(SRCS)" {
            expanded.extend(src_paths.iter().cloned());
            continue;
        }
        if raw == "$(OUTS)" {
            expanded.extend(out_paths.iter().cloned());
            continue;
        }
        expanded.push(expand_string(
            raw,
            package,
            &src_paths,
            &out_paths,
            all_inputs,
            outs,
            extra_macros,
        )?);
    }
    Ok(expanded)
}

fn expand_string(
    input: &str,
    package: &str,
    src_paths: &[String],
    out_paths: &[String],
    all_inputs: &[StagedInput],
    outs: &[String],
    extra_macros: &BTreeMap<String, String>,
) -> Result<String> {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("$(") {
        result.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find(')') else {
            bail!("unterminated macro expansion in '{input}'");
        };
        let token = after[..end].trim();
        if token == "SRCS" {
            result.push_str(&src_paths.join(" "));
        } else if token == "OUTS" {
            result.push_str(&out_paths.join(" "));
        } else if let Some(val) = extra_macros.get(token) {
            result.push_str(val);
        } else if let Some(name) = token.strip_prefix("OUT ") {
            let norm = normalize_rel_path(name.trim())?;
            if !outs.contains(&norm) {
                bail!("$(OUT {name}) references undeclared output");
            }
            result.push_str(&format!("out/{norm}"));
        } else if let Some(target_ref) = token.strip_prefix("location ") {
            let resolved = resolve_location(target_ref.trim(), package, all_inputs, outs)?;
            result.push_str(&resolved);
        } else {
            bail!("unknown macro '$({token})'");
        }
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}

fn resolve_location(
    raw_ref: &str,
    package: &str,
    all_inputs: &[StagedInput],
    outs: &[String],
) -> Result<String> {
    if outs.iter().any(|o| o == raw_ref) {
        return Ok(format!("out/{raw_ref}"));
    }
    let normalized_label = if raw_ref.starts_with("//") || raw_ref.starts_with(':') {
        let parsed = LabelRef::parse(raw_ref, package)?;
        match parsed.subtarget {
            Some(sub) => format!("{}[{sub}]", parsed.label.canonical()),
            None => parsed.label.canonical(),
        }
    } else if let Ok(label) = TargetLabel::parse(raw_ref, package) {
        label.canonical()
    } else {
        raw_ref.to_string()
    };
    let matches: Vec<&StagedInput> = all_inputs
        .iter()
        .filter(|i| i.ref_keys.iter().any(|k| k == raw_ref || k == &normalized_label))
        .collect();
    match matches.as_slice() {
        [single] => Ok(single.staged_rel.clone()),
        [] => bail!("$(location {raw_ref}) did not match any declared input or output"),
        _ => bail!("$(location {raw_ref}) matched multiple files; use a unique output or subtarget"),
    }
}

fn summarize_inputs(inputs: &[StagedInput]) -> Vec<(&[String], &str, &str, bool)> {
    // Preserve declared order and ref mappings because $(SRCS) and $(location ...) depend on them.
    inputs
        .iter()
        .map(|i| {
            (
                i.ref_keys.as_slice(),
                i.staged_rel.as_str(),
                i.sha256.as_str(),
                i.executable,
            )
        })
        .collect()
}

#[cfg(test)]
#[path = "../tests/unit_executor.rs"]
mod tests;
