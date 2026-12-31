use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::label::normalize_rel_path;

/// Captured stdout, stderr, exit code, and elapsed runtime for one subprocess invocation.
pub struct SubprocessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

/// Evaluates a `CmdArgsSpec` into an argument list using canonical paths relative to `exec_root`.
pub fn render_cmd_args(spec: &CmdArgsSpec, exec_root: &Path) -> Result<Vec<String>> {
    render_cmd_args_with_base(spec, exec_root, false, None)
}

fn render_cmd_args_with_base(
    spec: &CmdArgsSpec,
    exec_root: &Path,
    inherited_absolute: bool,
    inherited_relative_to: Option<&str>,
) -> Result<Vec<String>> {
    let absolute = spec.absolute || inherited_absolute;
    let relative_to = spec.relative_to.as_deref().or(inherited_relative_to);
    let mut rendered = Vec::new();
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) => rendered.push(apply_transforms(text, spec)?),
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                let rel = normalize_rel_path(&id.canonical_rel_path())?;
                rendered.push(apply_path_transforms(
                    &rel,
                    spec,
                    exec_root,
                    absolute,
                    relative_to,
                )?);
            }
            CmdArgPart::Nested(inner) => {
                for item in render_cmd_args_with_base(inner, exec_root, absolute, relative_to)? {
                    rendered.push(apply_transforms(&item, spec)?);
                }
            }
        }
    }
    let grouped = match &spec.delimiter {
        Some(delim) if !rendered.is_empty() => vec![rendered.join(delim)],
        Some(_) => Vec::new(),
        None => rendered,
    };
    let Some(prefix) = &spec.prepend else {
        return Ok(grouped);
    };
    let mut out = Vec::with_capacity(grouped.len() * 2);
    for item in grouped {
        out.push(prefix.clone());
        out.push(item);
    }
    Ok(out)
}

/// Renders a `CmdArgsSpec` into a single string suitable for environment variables or text files.
pub fn render_cmd_string(spec: &CmdArgsSpec, exec_root: &Path) -> Result<String> {
    let args = render_cmd_args(spec, exec_root)?;
    if spec.delimiter.is_some() {
        return Ok(args.join(""));
    }
    Ok(args.join("\n"))
}

/// Returns true when `raw` names an absolute host path rather than a `//` target label.
pub fn is_abs_host_path(raw: &str) -> bool {
    raw.starts_with('/') && !raw.starts_with("//")
}

/// Executes `argv` inside `cwd` with a cleared environment, private `TMPDIR`, and process-group isolation.
pub fn run_subprocess(
    exec_root: &Path,
    argv: &[String],
    env_map: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<SubprocessOutput> {
    let (program_raw, args) = argv
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("command expanded to empty argv"))?;
    let program = resolve_program(exec_root, program_raw, env_map)?;
    let tmp_dir = exec_root.join(".weld-tmp");
    fs::create_dir_all(&tmp_dir)?;
    let mut cmd = Command::new(&program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("TMPDIR", &tmp_dir)
        .stdin(Stdio::null());
    for (key, value) in env_map {
        cmd.env(key, value);
    }
    configure_process_group(&mut cmd);
    let start = Instant::now();
    let output = cmd
        .output()
        .with_context(|| format!("spawn '{}'", program.display()))?;
    let exit_code = output
        .status
        .code()
        .ok_or_else(|| anyhow::anyhow!("process '{}' terminated by signal", program.display()))?;
    Ok(SubprocessOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn resolve_program(
    exec_root: &Path,
    program_raw: &str,
    env_map: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    if is_abs_host_path(program_raw) {
        let path = PathBuf::from(program_raw);
        if !path.is_file() {
            bail!("declared absolute tool '{program_raw}' does not exist");
        }
        return Ok(path);
    }
    let staged = exec_root.join(program_raw);
    if staged.is_file() {
        return Ok(staged);
    }
    if !program_raw.contains('/')
        && let Some(explicit_path) = env_map.get("PATH")
    {
        for dir in env::split_paths(explicit_path) {
            let candidate = dir.join(program_raw);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!("tool '{program_raw}' not found in staged inputs or explicit PATH")
}

fn apply_transforms(value: &str, spec: &CmdArgsSpec) -> Result<String> {
    let formatted = match &spec.format {
        Some(template) => template.replace("{}", value),
        None => value.to_string(),
    };
    Ok(formatted)
}

fn apply_path_transforms(
    rel: &str,
    spec: &CmdArgsSpec,
    exec_root: &Path,
    absolute: bool,
    relative_to: Option<&str>,
) -> Result<String> {
    let adjusted = if absolute {
        exec_root.join(rel).to_string_lossy().to_string()
    } else if let Some(base) = relative_to {
        relative_path_from(rel, base)
    } else {
        rel.to_string()
    };
    apply_transforms(&adjusted, spec)
}

fn relative_path_from(target: &str, base: &str) -> String {
    let target_parts: Vec<&str> = Path::new(target)
        .components()
        .filter_map(|part| match part {
            Component::Normal(segment) => segment.to_str(),
            _ => None,
        })
        .collect();
    let base_parts: Vec<&str> = Path::new(base)
        .components()
        .filter_map(|part| match part {
            Component::Normal(segment) => segment.to_str(),
            _ => None,
        })
        .collect();
    let common = target_parts
        .iter()
        .zip(base_parts.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut out = vec![".."; base_parts.len() - common];
    for segment in &target_parts[common..] {
        out.push(*segment);
    }
    if out.is_empty() {
        return ".".to_string();
    }
    out.join("/")
}

#[cfg(unix)]
fn configure_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_cmd: &mut Command) {}
