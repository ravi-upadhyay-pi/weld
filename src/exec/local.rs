use std::collections::BTreeMap;
use std::env;
#[cfg(windows)]
use std::ffi::OsStr;
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::ErrorKind;
use std::io::Read;
#[cfg(windows)]
use std::iter;
#[cfg(unix)]
use std::mem;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::exec::sandbox::PreparedSandbox;
use crate::exec::sandbox::SandboxContext;
use crate::exec::sandbox::SandboxPolicy;
use crate::fs_util::is_abs_host_path;
#[cfg(not(windows))]
use crate::fs_util::is_executable;
use crate::fs_util::lock_exec_spawn;
use crate::fs_util::relative_path_from;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::SandboxMode;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::label::normalize_rel_path;

#[cfg(windows)]
const WINDOWS_SYSTEM_ENV_VARS: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "COMSPEC",
    "PATHEXT",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramData",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
];
#[cfg(windows)]
const WINDOWS_EXEC_EXTS: &[&str] = &[".exe", ".com", ".cmd", ".bat"];

/// Captured stdout, stderr, exit code, and elapsed runtime for one subprocess invocation.
pub struct SubprocessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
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

/// Executes `argv` inside `cwd` with a cleared environment, private `TMPDIR` /
/// `WELD_SCRATCH_PATH`, and process-group cleanup on exit or drop.
pub fn run_subprocess(
    exec_root: &Path,
    tmp_dir: &Path,
    argv: &[String],
    env_map: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<SubprocessOutput> {
    run_subprocess_sandboxed(exec_root, tmp_dir, argv, env_map, cwd, None)
}

/// Executes `argv` like `run_subprocess`, optionally restricting filesystem access via `sandbox`.
pub fn run_subprocess_sandboxed(
    exec_root: &Path,
    tmp_dir: &Path,
    argv: &[String],
    env_map: &BTreeMap<String, String>,
    cwd: &Path,
    sandbox: Option<&SandboxContext<'_>>,
) -> Result<SubprocessOutput> {
    let (program_raw, args) = argv
        .split_first()
        .ok_or_else(|| anyhow!("command expanded to empty argv"))?;
    let program = resolve_program(exec_root, program_raw, env_map)?;
    fs::create_dir_all(tmp_dir)?;
    let mut cmd = build_subprocess_command(&program, args, tmp_dir, env_map, cwd);
    let prepared_sandbox = prepare_sandbox(exec_root, tmp_dir, sandbox, &program, args, env_map)?;
    if let Some(sandbox_guard) = prepared_sandbox.as_ref() {
        sandbox_guard.attach(&mut cmd);
    }
    let start = Instant::now();
    let mut child = spawn_retrying_busy(&mut cmd, &program)?;
    drop(prepared_sandbox);
    let (wait_result, stdout_bytes, stderr_bytes) = collect_subprocess_io(&mut child, &program);
    let exit_code = wait_result?
        .code()
        .ok_or_else(|| anyhow!("process '{}' terminated by signal", program.display()))?;
    Ok(SubprocessOutput {
        exit_code,
        stdout: bytes_to_lossy_string(stdout_bytes),
        stderr: bytes_to_lossy_string(stderr_bytes),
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
            CmdArgPart::Literal(text) => rendered.push(apply_transforms(text, spec)),
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                let rel = normalize_rel_path(&id.canonical_rel_path())?;
                rendered.push(apply_path_transforms(
                    &rel,
                    spec,
                    exec_root,
                    absolute,
                    relative_to,
                    absolute_suffix,
                ));
            }
            CmdArgPart::Nested(inner) => push_formatted_items(
                &mut rendered,
                inner,
                spec,
                exec_root,
                absolute,
                relative_to,
                absolute_suffix,
                resolve_tset,
            )?,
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
                        push_formatted_items(
                            &mut rendered,
                            projected,
                            spec,
                            exec_root,
                            absolute,
                            relative_to,
                            absolute_suffix,
                            resolve_tset,
                        )?;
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

#[allow(clippy::too_many_arguments)]
fn push_formatted_items(
    out: &mut Vec<String>,
    inner: &CmdArgsSpec,
    outer: &CmdArgsSpec,
    exec_root: &Path,
    absolute: bool,
    relative_to: Option<&str>,
    absolute_suffix: Option<&str>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<()> {
    for item in render_cmd_args_with_base(
        inner,
        exec_root,
        absolute,
        relative_to,
        absolute_suffix,
        resolve_tset,
    )? {
        out.push(apply_transforms(&item, outer));
    }
    Ok(())
}

fn apply_transforms(value: &str, spec: &CmdArgsSpec) -> String {
    match &spec.format {
        Some(template) => template.replace("{}", value),
        None => value.to_string(),
    }
}

fn apply_path_transforms(
    rel: &str,
    spec: &CmdArgsSpec,
    exec_root: &Path,
    absolute: bool,
    relative_to: Option<&str>,
    absolute_suffix: Option<&str>,
) -> String {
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

fn build_subprocess_command(
    program: &Path,
    args: &[String],
    tmp_dir: &Path,
    env_map: &BTreeMap<String, String>,
    cwd: &Path,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("TMPDIR", tmp_dir)
        .env("WELD_SCRATCH_PATH", tmp_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        cmd.env("TEMP", tmp_dir).env("TMP", tmp_dir);
        for name in WINDOWS_SYSTEM_ENV_VARS {
            if let Some(value) = env::var_os(name) {
                cmd.env(name, value);
            }
        }
    }
    for (key, value) in env_map {
        cmd.env(key, value);
    }
    configure_process_group(&mut cmd);
    cmd
}

fn prepare_sandbox(
    exec_root: &Path,
    tmp_dir: &Path,
    sandbox: Option<&SandboxContext<'_>>,
    program: &Path,
    args: &[String],
    env_map: &BTreeMap<String, String>,
) -> Result<Option<PreparedSandbox>> {
    let Some(ctx) = sandbox.filter(|ctx| ctx.mode == SandboxMode::Auto) else {
        return Ok(None);
    };
    let policy = SandboxPolicy::for_action(exec_root, tmp_dir, ctx, program, args, env_map);
    PreparedSandbox::prepare(&policy)
}

fn collect_subprocess_io(
    child: &mut Child,
    program: &Path,
) -> (Result<ExitStatus>, Vec<u8>, Vec<u8>) {
    #[cfg(unix)]
    let mut pg_guard = ProcessGroupGuard::new(child.id());
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    thread::scope(|scope| {
        let out_handle = scope.spawn(move || read_optional_pipe(stdout_pipe));
        let err_handle = scope.spawn(move || read_optional_pipe(stderr_pipe));
        #[cfg(unix)]
        let waited = {
            let res = wait_and_reap_group(child, &mut pg_guard, program);
            if res.is_err() {
                pg_guard.kill_and_disarm();
            }
            res
        };
        #[cfg(not(unix))]
        let waited = child
            .wait()
            .with_context(|| format!("wait '{}'", program.display()));
        (
            waited,
            out_handle.join().unwrap_or_default(),
            err_handle.join().unwrap_or_default(),
        )
    })
}

fn read_optional_pipe(pipe: Option<impl Read>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut reader) = pipe {
        let _ = reader.read_to_end(&mut buf);
    }
    buf
}

fn bytes_to_lossy_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn resolve_program(
    exec_root: &Path,
    program_raw: &str,
    env_map: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    if is_abs_host_path(program_raw) {
        if let Some(found) = find_executable_candidate(Path::new(program_raw), false) {
            return Ok(found);
        }
        bail!("declared absolute tool '{program_raw}' does not exist or is not executable");
    }
    if let Some(found) = find_executable_candidate(&exec_root.join(program_raw), false) {
        return Ok(found);
    }
    if !program_raw.contains('/')
        && !program_raw.contains('\\')
        && let Some(explicit_path) = lookup_path_env(env_map)
    {
        for dir in env::split_paths(explicit_path) {
            if let Some(found) = find_executable_candidate(&dir.join(program_raw), true) {
                return Ok(found);
            }
        }
    }
    bail!("tool '{program_raw}' not found or not executable in staged inputs or explicit PATH")
}

fn lookup_path_env(env_map: &BTreeMap<String, String>) -> Option<&str> {
    #[cfg(windows)]
    {
        return env_map
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| value.as_str());
    }
    #[cfg(not(windows))]
    env_map.get("PATH").map(String::as_str)
}

#[cfg(windows)]
fn find_executable_candidate(base: &Path, prefer_exts: bool) -> Option<PathBuf> {
    if has_windows_exec_ext(base) {
        return is_executable_file(base).then(|| base.to_path_buf());
    }
    let with_ext = WINDOWS_EXEC_EXTS.iter().map(|ext| {
        let mut os = base.as_os_str().to_os_string();
        os.push(ext);
        PathBuf::from(os)
    });
    if prefer_exts {
        return with_ext
            .into_iter()
            .find(|candidate| is_executable_file(candidate));
    }
    iter::once(base.to_path_buf())
        .chain(with_ext)
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(windows)]
fn has_windows_exec_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    WINDOWS_EXEC_EXTS
        .iter()
        .any(|known| known[1..].eq_ignore_ascii_case(ext))
}

#[cfg(not(windows))]
fn find_executable_candidate(base: &Path, _prefer_exts: bool) -> Option<PathBuf> {
    is_executable_file(base).then(|| base.to_path_buf())
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(not(windows))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && is_executable(&meta))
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

    fn kill_and_disarm(&mut self) {
        if self.pgid > 0 {
            // SAFETY: `self.pgid` was assigned by `Command::process_group(0)` for this child.
            unsafe {
                libc::killpg(self.pgid, libc::SIGKILL);
            }
            self.pgid = 0;
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_and_disarm();
    }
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
    pg_guard.kill_and_disarm();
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
