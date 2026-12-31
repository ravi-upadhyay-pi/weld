use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::ErrorKind;
use std::io::Read;
#[cfg(unix)]
use std::mem;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::fs_util::is_executable;
use crate::fs_util::lock_exec_spawn;
use std::sync::Arc;

use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::label::normalize_rel_path;

/// Captured stdout, stderr, exit code, and elapsed runtime for one subprocess invocation.
pub struct SubprocessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

#[cfg(unix)]
struct ProcessGroupGuard {
    pgid: i32,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn new(pid: u32) -> Self {
        Self { pgid: pid as i32 }
    }

    fn disarm(&mut self) {
        self.pgid = 0;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.pgid > 0 {
            // SAFETY: `self.pgid` was assigned by `Command::process_group(0)` for this child.
            unsafe {
                libc::killpg(self.pgid, libc::SIGKILL);
            }
        }
    }
}

/// Evaluates a `CmdArgsSpec` into an argument list using canonical paths relative to `exec_root`.
pub fn render_cmd_args(spec: &CmdArgsSpec, exec_root: &Path) -> Result<Vec<String>> {
    render_cmd_args_with_tsets(spec, exec_root, &|_| None)
}

/// Evaluates a `CmdArgsSpec` into an argument list, lazily expanding `TSetProjection` nodes.
pub fn render_cmd_args_with_tsets(
    spec: &CmdArgsSpec,
    exec_root: &Path,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<Vec<String>> {
    render_cmd_args_with_base(spec, exec_root, false, None, None, resolve_tset)
}

/// Renders a `CmdArgsSpec` into a single string suitable for environment variables or text files.
pub fn render_cmd_string(spec: &CmdArgsSpec, exec_root: &Path) -> Result<String> {
    render_cmd_string_with_tsets(spec, exec_root, &|_| None)
}

/// Renders a `CmdArgsSpec` into a single string, lazily expanding `TSetProjection` nodes.
pub fn render_cmd_string_with_tsets(
    spec: &CmdArgsSpec,
    exec_root: &Path,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<String> {
    let args = render_cmd_args_with_tsets(spec, exec_root, resolve_tset)?;
    if spec.delimiter.is_some() {
        return Ok(args.join(""));
    }
    Ok(args.join("\n"))
}

/// Returns true when `raw` names a single absolute host path rather than a `//` label or `:` search path list.
pub fn is_abs_host_path(raw: &str) -> bool {
    raw.starts_with('/') && !raw.starts_with("//") && !raw.contains(':')
}

/// Executes `argv` inside `cwd` with a cleared environment, private `TMPDIR` /
/// `WELD_SCRATCH_PATH`, and process-group cleanup on exit or drop.
pub fn run_subprocess(
    exec_root: &Path,
    tmp_dir: &Path,
    argv: &[String],
    env_map: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<SubprocessOutput> {
    let (program_raw, args) = argv
        .split_first()
        .ok_or_else(|| anyhow!("command expanded to empty argv"))?;
    let program = resolve_program(exec_root, program_raw, env_map)?;
    fs::create_dir_all(tmp_dir)?;
    let mut cmd = Command::new(&program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("TMPDIR", tmp_dir)
        .env("WELD_SCRATCH_PATH", tmp_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env_map {
        cmd.env(key, value);
    }
    configure_process_group(&mut cmd);
    let start = Instant::now();
    let mut child = spawn_retrying_busy(&mut cmd, &program)?;
    #[cfg(unix)]
    let mut pg_guard = ProcessGroupGuard::new(child.id());
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let (stdout_bytes, stderr_bytes) = thread::scope(|scope| {
        let out_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stdout_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let err_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        (
            out_handle.join().unwrap_or_default(),
            err_handle.join().unwrap_or_default(),
        )
    });
    #[cfg(unix)]
    let status = wait_and_reap_group(&mut child, &mut pg_guard, &program)?;
    #[cfg(not(unix))]
    let status = child
        .wait()
        .with_context(|| format!("wait '{}'", program.display()))?;
    let exit_code = status
        .code()
        .ok_or_else(|| anyhow!("process '{}' terminated by signal", program.display()))?;
    Ok(SubprocessOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
        stderr: String::from_utf8_lossy(&stderr_bytes).to_string(),
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn render_cmd_args_with_base(
    spec: &CmdArgsSpec,
    exec_root: &Path,
    inherited_absolute: bool,
    inherited_relative_to: Option<&str>,
    inherited_absolute_suffix: Option<&str>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<Vec<String>> {
    let absolute = spec.absolute || inherited_absolute;
    let relative_to = spec.relative_to.as_deref().or(inherited_relative_to);
    let absolute_suffix = spec
        .absolute_suffix
        .as_deref()
        .or(inherited_absolute_suffix);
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
                    absolute_suffix,
                )?);
            }
            CmdArgPart::Nested(inner) => {
                for item in render_cmd_args_with_base(
                    inner,
                    exec_root,
                    absolute,
                    relative_to,
                    absolute_suffix,
                    resolve_tset,
                )? {
                    rendered.push(apply_transforms(&item, spec)?);
                }
            }
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => {
                let tset = TSet {
                    root_id: root_id.clone(),
                };
                for (_, node) in tset.traverse(*order, resolve_tset) {
                    if let Some(projected) = node.args_projections.get(name) {
                        for item in render_cmd_args_with_base(
                            projected,
                            exec_root,
                            absolute,
                            relative_to,
                            absolute_suffix,
                            resolve_tset,
                        )? {
                            rendered.push(apply_transforms(&item, spec)?);
                        }
                    }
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

fn resolve_program(
    exec_root: &Path,
    program_raw: &str,
    env_map: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    if is_abs_host_path(program_raw) {
        let path = PathBuf::from(program_raw);
        if is_executable_file(&path) {
            return Ok(path);
        }
        bail!("declared absolute tool '{program_raw}' does not exist or is not executable");
    }
    let staged = exec_root.join(program_raw);
    if is_executable_file(&staged) {
        return Ok(staged);
    }
    if !program_raw.contains('/')
        && let Some(explicit_path) = env_map.get("PATH")
    {
        for dir in env::split_paths(explicit_path) {
            let candidate = dir.join(program_raw);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    bail!("tool '{program_raw}' not found or not executable in staged inputs or explicit PATH")
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && is_executable(&meta))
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
    absolute_suffix: Option<&str>,
) -> Result<String> {
    let mut adjusted = if absolute {
        exec_root.join(rel).to_string_lossy().to_string()
    } else if let Some(base) = relative_to {
        relative_path_from(rel, base)
    } else {
        rel.to_string()
    };
    if let Some(suffix) = absolute_suffix {
        adjusted.push_str(suffix);
    }
    apply_transforms(&adjusted, spec)
}

/// Computes a normalized relative path from `base` to `target`.
pub fn relative_path_from(target: &str, base: &str) -> String {
    let target_parts = normalized_components(target);
    let base_parts = normalized_components(base);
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

fn normalized_components(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(segment) => {
                if let Some(text) = segment.to_str() {
                    parts.push(text);
                }
            }
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts
}

#[cfg(unix)]
fn wait_and_reap_group(
    process: &mut Child,
    pg_guard: &mut ProcessGroupGuard,
    program: &Path,
) -> Result<ExitStatus> {
    let pid = process.id() as libc::id_t;
    // Wait without reaping so the zombie pins `pid`/`pgid` while killing stragglers.
    loop {
        let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
        let rc =
            unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err).with_context(|| format!("waitid '{}'", program.display()));
    }
    unsafe {
        libc::killpg(pg_guard.pgid, libc::SIGKILL);
    }
    pg_guard.disarm();
    process
        .wait()
        .with_context(|| format!("wait '{}'", program.display()))
}

#[cfg(unix)]
fn configure_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_cmd: &mut Command) {}

/// Retries `Command::spawn` on transient Linux `ETXTBSY` races between concurrent `fork` and file writes.
fn spawn_retrying_busy(cmd: &mut Command, program: &Path) -> Result<Child> {
    let mut delay_ms = 1u64;
    for attempt in 0..10 {
        let spawned = {
            let _spawn_guard = lock_exec_spawn();
            cmd.spawn()
        };
        match spawned {
            Ok(child) => return Ok(child),
            Err(err) if is_text_file_busy(&err) && attempt < 9 => {
                thread::sleep(Duration::from_millis(delay_ms));
                delay_ms = (delay_ms * 2).min(50);
            }
            Err(err) => {
                return Err(err).with_context(|| format!("spawn '{}'", program.display()));
            }
        }
    }
    unreachable!("loop always returns on last attempt")
}

#[cfg(unix)]
fn is_text_file_busy(err: &io::Error) -> bool {
    err.kind() == ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(libc::ETXTBSY)
}

#[cfg(not(unix))]
fn is_text_file_busy(_err: &io::Error) -> bool {
    false
}
