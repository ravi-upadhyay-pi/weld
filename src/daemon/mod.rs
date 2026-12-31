use std::env;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::DaemonCommand;
use crate::cli::progress::ProgressReporter;
use crate::model::CommandOutput;

/// Persisted metadata identifying a live workspace daemon process and binary fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonMeta {
    pub pid: u32,
    pub exe_path: String,
    pub exe_mtime_secs: u64,
    pub exe_mtime_nanos: u32,
    pub exe_size: u64,
    pub version: String,
}

/// Request sent from the thin CLI client to the resident workspace daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientRequest {
    Run {
        cli_args: Vec<String>,
        cwd: String,
        env_overrides: Vec<(String, String)>,
    },
    Status,
    Stop,
}

/// Streamed response frame emitted by the resident workspace daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerFrame {
    Progress(String),
    Stderr(String),
    Finished(CommandResponse),
}

/// Final response payload returned once a daemon command completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResponse {
    pub ok: bool,
    pub exit_code: u8,
    pub output_json: Option<String>,
    pub run_exec: Option<(String, Vec<String>, Vec<String>)>,
    pub daemon_pid: u32,
    pub error: Option<String>,
}

impl CommandResponse {
    /// Decodes the embedded `CommandOutput` JSON payload, if present.
    pub fn decode_output(&self) -> Result<Option<CommandOutput>> {
        self.output_json
            .as_deref()
            .map(|raw| serde_json::from_str(raw).map_err(Into::into))
            .transpose()
    }
}

/// Returns true when this CLI invocation should execute through the resident workspace daemon.
pub fn is_daemon_eligible(args: &CliArgs) -> bool {
    if !cfg!(unix) || args.no_daemon {
        return false;
    }
    if env_truthy("WELD_NO_DAEMON") || env_truthy("CI") || env_truthy("GITHUB_ACTIONS") {
        return false;
    }
    matches!(
        args.command,
        Command::Build { .. } | Command::Test { .. } | Command::Run { .. } | Command::Uquery { .. }
    )
}

fn env_truthy(name: &str) -> bool {
    env::var(name).is_ok_and(|val| val == "1" || val.eq_ignore_ascii_case("true"))
}

/// Dispatches `weld daemon <start|stop|status|serve>`.
pub fn handle_daemon_command(command: &DaemonCommand, repo_root: &Path, json: bool) -> Result<u8> {
    #[cfg(unix)]
    {
        unix::handle_daemon_command(command, repo_root, json)
    }
    #[cfg(not(unix))]
    {
        let _ = (command, repo_root, json);
        anyhow::bail!("weld daemon is only supported on Unix platforms")
    }
}

/// Runs a CLI command against the repo's resident daemon, auto-starting or restarting it as needed.
pub fn run_command_via_daemon(
    repo_root: &Path,
    raw_args: &[String],
    cwd: &Path,
    progress: &ProgressReporter,
) -> Result<CommandResponse> {
    #[cfg(unix)]
    {
        unix::run_command_via_daemon(repo_root, raw_args, cwd, progress)
    }
    #[cfg(not(unix))]
    {
        let _ = (repo_root, raw_args, cwd, progress);
        anyhow::bail!("weld daemon is only supported on Unix platforms")
    }
}

/// Stops any running daemon registered for `repo_root` and waits briefly for shutdown.
pub fn stop_if_running(repo_root: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        unix::stop_if_running(repo_root)
    }
    #[cfg(not(unix))]
    {
        let _ = repo_root;
        Ok(())
    }
}

#[cfg(unix)]
mod unix {
    use std::env;
    use std::fs;
    use std::io::ErrorKind;
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixListener;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::process;
    use std::process::Command as ProcessCommand;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;
    use std::time::UNIX_EPOCH;

    use anyhow::Context;
    use anyhow::Result;
    use anyhow::anyhow;
    use anyhow::bail;
    use clap::Parser;
    use libc::POLLIN;
    use libc::pollfd;
    use parking_lot::Mutex;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::ClientRequest;
    use super::CommandResponse;
    use super::DaemonMeta;
    use super::ServerFrame;
    use crate::changes::refresh_ignored_inputs;
    use crate::cli::CliArgs;
    use crate::cli::Command;
    use crate::cli::DaemonCommand;
    use crate::cli::WELD_VERSION;
    use crate::cli::progress::ProgressReporter;
    use crate::engine::WorkspaceRuntime;
    use crate::engine::commands::command_name;
    use crate::engine::commands::failed_output;
    use crate::engine::commands::should_commit;
    use crate::engine::execute_on_runtime;
    use crate::model::label::infer_current_package;

    const SOCKET_NAME: &str = "daemon.sock";
    const META_NAME: &str = "daemon.meta";
    const DEFAULT_IDLE_SECS: u64 = 1800;
    const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
    const POLL_INTERVAL_MS: i32 = 200;

    struct ServerState {
        runtime: WorkspaceRuntime,
        meta: DaemonMeta,
        socket_path: PathBuf,
        meta_path: PathBuf,
        command_lock: Mutex<()>,
        last_activity: Mutex<Instant>,
        shutdown: AtomicBool,
    }

    pub(super) fn handle_daemon_command(
        command: &DaemonCommand,
        repo_root: &Path,
        json_out: bool,
    ) -> Result<u8> {
        let canonical = fs::canonicalize(repo_root)?;
        match command {
            DaemonCommand::Start => {
                let meta = ensure_daemon(&canonical)?;
                if json_out {
                    println!("{}", json!({"ok": true, "running": true, "meta": meta}));
                } else {
                    println!("Daemon running (pid {})", meta.pid);
                }
                Ok(0)
            }
            DaemonCommand::Stop => {
                let stopped = stop_daemon_inner(&canonical)?;
                if json_out {
                    println!("{}", json!({"ok": true, "stopped": stopped}));
                } else if stopped {
                    println!("Daemon stopped");
                } else {
                    println!("Daemon not running");
                }
                Ok(0)
            }
            DaemonCommand::Status => {
                match query_live_daemon(&canonical) {
                    Some(meta) => {
                        if json_out {
                            println!("{}", json!({"ok": true, "running": true, "meta": meta}));
                        } else {
                            println!(
                                "Daemon running (pid {}, version {})",
                                meta.pid, meta.version
                            );
                        }
                    }
                    None => {
                        if json_out {
                            println!("{}", json!({"ok": true, "running": false}));
                        } else {
                            println!("Daemon not running");
                        }
                    }
                }
                Ok(0)
            }
            DaemonCommand::Serve => serve_daemon(&canonical).map(|()| 0),
        }
    }

    pub(super) fn run_command_via_daemon(
        repo_root: &Path,
        raw_args: &[String],
        cwd: &Path,
        progress: &ProgressReporter,
    ) -> Result<CommandResponse> {
        let canonical = fs::canonicalize(repo_root)?;
        ensure_daemon(&canonical)?;
        let sock_path = socket_path(&canonical);
        let mut stream = UnixStream::connect(&sock_path)
            .with_context(|| format!("connect daemon socket {}", sock_path.display()))?;
        let req = ClientRequest::Run {
            cli_args: raw_args.to_vec(),
            cwd: cwd.to_string_lossy().to_string(),
            env_overrides: Vec::new(),
        };
        write_frame(&mut stream, &req)?;
        loop {
            let frame: ServerFrame = read_frame(&mut stream)?;
            match frame {
                ServerFrame::Progress(line) => progress.emit_external_line(&line),
                ServerFrame::Stderr(msg) => progress.emit_external_error(&msg),
                ServerFrame::Finished(resp) => return Ok(resp),
            }
        }
    }

    pub(super) fn stop_if_running(repo_root: &Path) -> Result<()> {
        if !repo_root.join("weld-out").join(SOCKET_NAME).exists()
            && !repo_root.join("weld-out").join(META_NAME).exists()
        {
            return Ok(());
        }
        let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let _ = stop_daemon_inner(&canonical)?;
        Ok(())
    }

    fn ensure_daemon(repo_root: &Path) -> Result<DaemonMeta> {
        let expected = current_exe_meta()?;
        if let Some(live) = query_live_daemon(repo_root) {
            if live.exe_path == expected.exe_path
                && live.exe_mtime_secs == expected.exe_mtime_secs
                && live.exe_mtime_nanos == expected.exe_mtime_nanos
                && live.exe_size == expected.exe_size
                && live.version == expected.version
            {
                return Ok(live);
            }
            let _ = stop_daemon_inner(repo_root);
        } else {
            cleanup_stale_files(repo_root);
        }
        spawn_daemon(repo_root)?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(live) = query_live_daemon(repo_root) {
                return Ok(live);
            }
            thread::sleep(Duration::from_millis(20));
        }
        bail!(
            "timed out waiting for weld daemon at {}",
            socket_path(repo_root).display()
        )
    }

    fn spawn_daemon(repo_root: &Path) -> Result<()> {
        let exe = env::current_exe().context("locate current weld executable")?;
        let mut cmd = ProcessCommand::new(exe);
        cmd.arg("--repo")
            .arg(repo_root)
            .args(["daemon", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().context("spawn weld daemon process")?;
        Ok(())
    }

    fn serve_daemon(repo_root: &Path) -> Result<()> {
        let out_dir = repo_root.join("weld-out");
        fs::create_dir_all(&out_dir)?;
        let sock_path = socket_path(repo_root);
        let meta_file = meta_path(repo_root);
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)
            .with_context(|| format!("bind daemon socket {}", sock_path.display()))?;
        listener.set_nonblocking(true)?;
        let runtime = WorkspaceRuntime::open(repo_root, true, None)?;
        let meta = current_exe_meta()?;
        write_meta(&meta_file, &meta)?;
        let idle_timeout = read_idle_timeout();
        let state = Arc::new(ServerState {
            runtime,
            meta,
            socket_path: sock_path.clone(),
            meta_path: meta_file.clone(),
            command_lock: Mutex::new(()),
            last_activity: Mutex::new(Instant::now()),
            shutdown: AtomicBool::new(false),
        });
        let raw_fd = listener.as_raw_fd();
        loop {
            if state.shutdown.load(Ordering::Acquire) {
                break;
            }
            if state.last_activity.lock().elapsed() >= idle_timeout {
                break;
            }
            let mut pfd = pollfd {
                fd: raw_fd,
                events: POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, POLL_INTERVAL_MS) };
            if ready <= 0 {
                continue;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    *state.last_activity.lock() = Instant::now();
                    let worker_state = Arc::clone(&state);
                    thread::spawn(move || {
                        handle_client(worker_state, stream);
                    });
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
                Err(_) => break,
            }
        }
        let _ = fs::remove_file(&state.socket_path);
        let _ = fs::remove_file(&state.meta_path);
        Ok(())
    }

    fn handle_client(state: Arc<ServerState>, mut stream: UnixStream) {
        let _ = stream.set_nonblocking(false);
        let Ok(request) = read_frame::<ClientRequest>(&mut stream) else {
            return;
        };
        match request {
            ClientRequest::Status => {
                let _ = write_frame(
                    &mut stream,
                    &ServerFrame::Finished(CommandResponse {
                        ok: true,
                        exit_code: 0,
                        output_json: None,
                        run_exec: None,
                        daemon_pid: state.meta.pid,
                        error: None,
                    }),
                );
            }
            ClientRequest::Stop => {
                state.shutdown.store(true, Ordering::Release);
                let _ = write_frame(
                    &mut stream,
                    &ServerFrame::Finished(CommandResponse {
                        ok: true,
                        exit_code: 0,
                        output_json: None,
                        run_exec: None,
                        daemon_pid: state.meta.pid,
                        error: None,
                    }),
                );
            }
            ClientRequest::Run { cli_args, cwd, .. } => {
                let _guard = state.command_lock.lock();
                *state.last_activity.lock() = Instant::now();
                let writer = Arc::new(Mutex::new(stream));
                let resp = execute_daemon_request(&state, &cli_args, Path::new(&cwd), &writer);
                *state.last_activity.lock() = Instant::now();
                let _ = write_frame(&mut *writer.lock(), &ServerFrame::Finished(resp));
            }
        }
    }

    fn execute_daemon_request(
        state: &ServerState,
        cli_args: &[String],
        cwd: &Path,
        writer: &Arc<Mutex<UnixStream>>,
    ) -> CommandResponse {
        let start = Instant::now();
        let parsed = match CliArgs::try_parse_from(cli_args) {
            Ok(args) => args,
            Err(err) => {
                return CommandResponse {
                    ok: false,
                    exit_code: 2,
                    output_json: None,
                    run_exec: None,
                    daemon_pid: state.meta.pid,
                    error: Some(err.to_string()),
                };
            }
        };
        let progress_writer = Arc::clone(writer);
        let err_writer = Arc::clone(writer);
        let progress = ProgressReporter::with_stream(
            parsed.progress,
            parsed.json,
            Arc::new(move |line| {
                let _ = write_frame(
                    &mut *progress_writer.lock(),
                    &ServerFrame::Progress(line.to_string()),
                );
            }),
            Arc::new(move |msg| {
                let _ = write_frame(
                    &mut *err_writer.lock(),
                    &ServerFrame::Stderr(msg.to_string()),
                );
            }),
        );
        if let Command::Run { target, args } = &parsed.command {
            let outcome =
                prepare_daemon_run(&state.runtime, &parsed, target, args, cwd, &progress, start);
            return match outcome {
                Ok((output, run_exec)) => CommandResponse {
                    ok: output.ok,
                    exit_code: u8::from(!output.ok),
                    output_json: serde_json::to_string(&output).ok(),
                    run_exec: Some(run_exec),
                    daemon_pid: state.meta.pid,
                    error: None,
                },
                Err(err) => {
                    let msg = format!("{err:#}");
                    let output = failed_output("run", msg.clone());
                    CommandResponse {
                        ok: false,
                        exit_code: 1,
                        output_json: serde_json::to_string(&output).ok(),
                        run_exec: None,
                        daemon_pid: state.meta.pid,
                        error: Some(msg),
                    }
                }
            };
        }
        match execute_on_runtime(&state.runtime, &parsed, cwd, &progress, start) {
            Ok(output) => {
                let exit_code = if output.ok {
                    0
                } else {
                    output
                        .run_exit_code
                        .map_or(1, |code| code.clamp(1, 255) as u8)
                };
                let error = output.error.clone();
                CommandResponse {
                    ok: output.ok,
                    exit_code,
                    output_json: serde_json::to_string(&output).ok(),
                    run_exec: None,
                    daemon_pid: state.meta.pid,
                    error,
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let output = failed_output(command_name(&parsed.command), msg.clone());
                CommandResponse {
                    ok: false,
                    exit_code: 1,
                    output_json: serde_json::to_string(&output).ok(),
                    run_exec: None,
                    daemon_pid: state.meta.pid,
                    error: Some(msg),
                }
            }
        }
    }

    fn prepare_daemon_run(
        runtime: &WorkspaceRuntime,
        args: &CliArgs,
        target: &str,
        run_args: &[String],
        cwd: &Path,
        progress: &ProgressReporter,
        start: Instant,
    ) -> Result<(
        crate::model::CommandOutput,
        (String, Vec<String>, Vec<String>),
    )> {
        progress.set_phase("Resolving");
        let session = runtime.begin_command(args, progress.clone())?;
        let current_pkg = infer_current_package(&runtime.root_repo_dir, cwd);
        let (prog_path, fixed_args, mut output) =
            session.prepare_executable(target, &current_pkg)?;
        if should_commit(&args.command, &output) {
            for (repo_id, entry) in &session.repo_graph.repos {
                if session.dirty_or_new_source_repos.contains(repo_id) {
                    refresh_ignored_inputs(repo_id, &entry.root_dir, session.store.as_ref())?;
                }
            }
            session.cache.local().flush_stamps()?;
            session.store.commit()?;
        }
        session.finalize_stats(&mut output.stats, start);
        Ok((
            output,
            (
                prog_path.to_string_lossy().to_string(),
                fixed_args,
                run_args.to_vec(),
            ),
        ))
    }

    fn query_live_daemon(repo_root: &Path) -> Option<DaemonMeta> {
        let sock_path = socket_path(repo_root);
        let mut stream = UnixStream::connect(&sock_path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        write_frame(&mut stream, &ClientRequest::Status).ok()?;
        let ServerFrame::Finished(resp) = read_frame::<ServerFrame>(&mut stream).ok()? else {
            return None;
        };
        if !resp.ok {
            return None;
        }
        read_meta(&meta_path(repo_root)).or_else(|| {
            Some(DaemonMeta {
                pid: resp.daemon_pid,
                exe_path: String::new(),
                exe_mtime_secs: 0,
                exe_mtime_nanos: 0,
                exe_size: 0,
                version: String::new(),
            })
        })
    }

    fn stop_daemon_inner(repo_root: &Path) -> Result<bool> {
        let sock_path = socket_path(repo_root);
        let stored_pid = read_meta(&meta_path(repo_root)).map(|meta| meta.pid);
        let mut sent_stop = false;
        if let Ok(mut stream) = UnixStream::connect(&sock_path) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            if write_frame(&mut stream, &ClientRequest::Stop).is_ok() {
                let _ = read_frame::<ServerFrame>(&mut stream);
                sent_stop = true;
            }
        }
        if !sent_stop {
            if let Some(pid) = stored_pid
                && pid_alive(pid)
            {
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                sent_stop = true;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let sock_gone = !sock_path.exists();
            let proc_gone = stored_pid.is_none_or(|pid| !pid_alive(pid));
            if sock_gone && proc_gone {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        cleanup_stale_files(repo_root);
        Ok(sent_stop)
    }

    fn pid_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    fn cleanup_stale_files(repo_root: &Path) {
        let _ = fs::remove_file(socket_path(repo_root));
        let _ = fs::remove_file(meta_path(repo_root));
    }

    fn socket_path(repo_root: &Path) -> PathBuf {
        repo_root.join("weld-out").join(SOCKET_NAME)
    }

    fn meta_path(repo_root: &Path) -> PathBuf {
        repo_root.join("weld-out").join(META_NAME)
    }

    fn current_exe_meta() -> Result<DaemonMeta> {
        let exe = env::current_exe().context("locate current weld executable")?;
        let meta = fs::metadata(&exe).with_context(|| format!("stat {}", exe.display()))?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        Ok(DaemonMeta {
            pid: process::id(),
            exe_path: exe.to_string_lossy().to_string(),
            exe_mtime_secs: modified.as_secs(),
            exe_mtime_nanos: modified.subsec_nanos(),
            exe_size: meta.len(),
            version: WELD_VERSION.to_string(),
        })
    }

    fn read_idle_timeout() -> Duration {
        let secs = env::var("WELD_DAEMON_IDLE_SECS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(DEFAULT_IDLE_SECS);
        Duration::from_secs(secs.max(1))
    }

    fn write_meta(path: &Path, meta: &DaemonMeta) -> Result<()> {
        let encoded = serde_json::to_vec_pretty(meta)?;
        fs::write(path, encoded)?;
        Ok(())
    }

    fn read_meta(path: &Path) -> Option<DaemonMeta> {
        let raw = fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
        let payload = postcard::to_allocvec(value).map_err(|err| anyhow!("{err}"))?;
        if payload.len() > MAX_FRAME_BYTES {
            bail!(
                "daemon frame exceeds maximum size ({} bytes)",
                payload.len()
            );
        }
        let len = (payload.len() as u32).to_le_bytes();
        stream.write_all(&len)?;
        stream.write_all(&payload)?;
        stream.flush()?;
        Ok(())
    }

    fn read_frame<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > MAX_FRAME_BYTES {
            bail!("daemon frame exceeds maximum size ({len} bytes)");
        }
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload)?;
        postcard::from_bytes(&payload).map_err(|err| anyhow!("decode daemon frame: {err}"))
    }
}
