use std::env;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::DaemonCommand;
use crate::cli::progress::ProgressReporter;
use crate::cli::progress::UiEvent;
use crate::model::CommandOutput;

/// Persisted metadata identifying a live workspace daemon process, socket, and environment fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonMeta {
    pub pid: u32,
    pub exe_path: String,
    pub exe_mtime_secs: u64,
    pub exe_mtime_nanos: u32,
    pub exe_size: u64,
    pub version: String,
    pub socket_path: String,
    pub env_fingerprint: String,
}

/// Request sent from the thin CLI client to the resident workspace daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientRequest {
    Run {
        cli_args: Vec<String>,
        cwd: String,
        stream_events: bool,
    },
    Status,
    Stop,
    Flush,
}

/// Streamed response frame emitted by the resident workspace daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerFrame {
    Event(UiEvent),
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
    if env_truthy("WELD_NO_DAEMON")
        || env_truthy("CI")
        || env_truthy("GITHUB_ACTIONS")
        || env_truthy("WELD_VERIFY_CAS")
        || env_non_empty("GIT_DIR")
        || env_non_empty("GIT_WORK_TREE")
    {
        return false;
    }
    matches!(
        args.command,
        Command::Build { .. }
            | Command::Test { .. }
            | Command::Run { .. }
            | Command::Uquery { .. }
            | Command::Cquery { .. }
            | Command::Aquery { .. }
    )
}

fn env_truthy(name: &str) -> bool {
    env::var(name).is_ok_and(|val| val == "1" || val.eq_ignore_ascii_case("true"))
}

fn env_non_empty(name: &str) -> bool {
    env::var_os(name).is_some_and(|val| !val.is_empty())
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
    stream_events: bool,
    progress: &ProgressReporter,
) -> Result<CommandResponse> {
    #[cfg(unix)]
    {
        unix::run_command_via_daemon(repo_root, raw_args, cwd, stream_events, progress)
    }
    #[cfg(not(unix))]
    {
        let _ = (repo_root, raw_args, cwd, stream_events, progress);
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

/// Flushes a live daemon's warm graph overlay and CAS stamps to SQLite, returning true if flushed.
pub fn flush_if_running(repo_root: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        unix::flush_if_running(repo_root)
    }
    #[cfg(not(unix))]
    {
        let _ = repo_root;
        Ok(false)
    }
}

#[cfg(unix)]
mod unix {
    use std::env;
    use std::fs;
    use std::fs::File;
    use std::fs::OpenOptions;
    use std::fs::Permissions;
    use std::fs::TryLockError;
    use std::io::ErrorKind;
    use std::io::Read;
    use std::io::Write;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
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
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::thread::JoinHandle;
    use std::time::Duration;
    use std::time::Instant;
    use std::time::UNIX_EPOCH;

    use anyhow::Context;
    use anyhow::Result;
    use anyhow::anyhow;
    use anyhow::bail;
    use clap::Parser;
    use libc::POLLIN;
    use libc::SIGINT;
    use libc::SIGTERM;
    use libc::c_int;
    use libc::c_void;
    use libc::pollfd;
    use libc::sigaction;
    use libc::sigemptyset;
    use parking_lot::Mutex;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::ClientRequest;
    use super::CommandResponse;
    use super::DaemonMeta;
    use super::ServerFrame;
    use crate::cli::CliArgs;
    use crate::cli::Command;
    use crate::cli::DaemonCommand;
    use crate::cli::WELD_VERSION;
    use crate::cli::progress::BuildPhase;
    use crate::cli::progress::ProgressReporter;
    use crate::engine::WorkspaceRuntime;
    use crate::engine::commands::command_name;
    use crate::engine::commands::failed_output_from_error;
    use crate::engine::commit_session_state;
    use crate::engine::execute_on_runtime;
    use crate::fs_util::atomic_write_bytes;
    use crate::fs_util::sha256_bytes;
    use crate::model::CommandOutput;
    use crate::model::label::infer_current_package;
    use crate::repo::git_fetch::ensure_private_cache_dir;

    const META_NAME: &str = "daemon.meta";
    const LOCK_NAME: &str = "daemon.lock";
    const DEFAULT_IDLE_SECS: u64 = 1800;
    const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
    const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
    const POLL_INTERVAL_MS: i32 = 200;

    static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);

    struct ServerState {
        runtime: WorkspaceRuntime,
        meta: DaemonMeta,
        socket_path: PathBuf,
        meta_path: PathBuf,
        command_lock: Mutex<()>,
        active_runs: AtomicUsize,
        last_activity: Mutex<Instant>,
        shutdown: AtomicBool,
    }

    struct ActiveRunGuard<'a>(&'a ServerState);

    impl Drop for ActiveRunGuard<'_> {
        fn drop(&mut self) {
            *self.0.last_activity.lock() = Instant::now();
            self.0.active_runs.fetch_sub(1, Ordering::AcqRel);
        }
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
        stream_events: bool,
        progress: &ProgressReporter,
    ) -> Result<CommandResponse> {
        let canonical = fs::canonicalize(repo_root)?;
        let expected = current_exe_meta(Path::new(""))?;
        let req = ClientRequest::Run {
            cli_args: raw_args.to_vec(),
            cwd: cwd.to_string_lossy().to_string(),
            stream_events,
        };
        let initial_sock = read_meta(&meta_path(&canonical))
            .filter(|meta| meta_matches(meta, &expected))
            .map(|meta| PathBuf::from(meta.socket_path));
        if let Some(sock_path) = initial_sock {
            match try_run_once(&sock_path, &req, progress) {
                Ok(resp) => return Ok(resp),
                Err(err) if is_retryable_daemon_error(&err) => {}
                Err(err) => return Err(err),
            }
        }
        let meta = ensure_daemon(&canonical)?;
        let sock_path = PathBuf::from(meta.socket_path);
        match try_run_once(&sock_path, &req, progress) {
            Ok(resp) => Ok(resp),
            Err(err) if is_retryable_daemon_error(&err) => {
                progress.reset();
                let restarted = ensure_daemon(&canonical)?;
                try_run_once(Path::new(&restarted.socket_path), &req, progress)
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn stop_if_running(repo_root: &Path) -> Result<()> {
        let out_dir = repo_root.join("weld-out");
        if !out_dir.join(META_NAME).exists() && !out_dir.join(LOCK_NAME).exists() {
            return Ok(());
        }
        let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let _ = stop_daemon_inner(&canonical)?;
        Ok(())
    }

    pub(super) fn flush_if_running(repo_root: &Path) -> Result<bool> {
        let canonical = match fs::canonicalize(repo_root) {
            Ok(path) => path,
            Err(_) => return Ok(false),
        };
        if !daemon_lock_held(&canonical) {
            return Ok(false);
        }
        let sock_path = read_meta(&meta_path(&canonical))
            .map(|meta| PathBuf::from(meta.socket_path))
            .or_else(|| compute_socket_path(&canonical).ok());
        let Some(path) = sock_path else {
            return Ok(false);
        };
        let Ok(mut stream) = UnixStream::connect(&path) else {
            return Ok(false);
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        write_frame(&mut stream, &ClientRequest::Flush)?;
        match read_frame::<ServerFrame>(&mut stream)? {
            ServerFrame::Finished(resp) if resp.ok => {
                Ok(resp.output_json.as_deref() == Some("true"))
            }
            ServerFrame::Finished(resp) => {
                bail!(
                    "{}",
                    resp.error
                        .unwrap_or_else(|| "daemon flush failed".to_string())
                )
            }
            ServerFrame::Event(_) => Ok(true),
        }
    }

    fn try_run_once(
        sock_path: &Path,
        req: &ClientRequest,
        progress: &ProgressReporter,
    ) -> Result<CommandResponse> {
        let mut stream = UnixStream::connect(sock_path)
            .with_context(|| format!("connect daemon socket {}", sock_path.display()))?;
        write_frame(&mut stream, req)?;
        let mut first_frame = true;
        loop {
            let frame: ServerFrame = read_frame(&mut stream).map_err(|err| {
                if first_frame {
                    err.context("read initial daemon response frame")
                } else {
                    err
                }
            })?;
            first_frame = false;
            match frame {
                ServerFrame::Event(event) => progress.emit(event),
                ServerFrame::Finished(resp) => return Ok(resp),
            }
        }
    }

    fn is_retryable_daemon_error(err: &anyhow::Error) -> bool {
        err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| {
                    matches!(
                        io_err.kind(),
                        ErrorKind::ConnectionRefused
                            | ErrorKind::BrokenPipe
                            | ErrorKind::UnexpectedEof
                            | ErrorKind::NotFound
                    )
                })
        })
    }

    fn ensure_daemon(repo_root: &Path) -> Result<DaemonMeta> {
        let expected = current_exe_meta(Path::new(""))?;
        if let Some(live) = query_live_daemon(repo_root) {
            if meta_matches(&live, &expected) {
                return Ok(live);
            }
            let _ = stop_daemon_inner(repo_root);
        } else {
            cleanup_stale_files(repo_root);
        }
        spawn_daemon(repo_root)?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(live) = query_live_daemon(repo_root)
                && meta_matches(&live, &expected)
            {
                return Ok(live);
            }
            thread::sleep(Duration::from_millis(20));
        }
        let sock_display = compute_socket_path(repo_root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<unknown>".to_string());
        bail!("timed out waiting for weld daemon at {sock_display}")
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
        let Some(_daemon_lock) = try_lock_daemon(repo_root)? else {
            return Ok(());
        };
        SHUTDOWN_SIGNALED.store(false, Ordering::Release);
        install_shutdown_handlers();
        let runtime = WorkspaceRuntime::open(repo_root, true, None)?;
        let sock_path = compute_socket_path(repo_root)?;
        let meta_file = meta_path(repo_root);
        let meta = current_exe_meta(&sock_path)?;
        let encoded_meta = serde_json::to_vec_pretty(&meta)?;
        atomic_write_bytes(&meta_file, &encoded_meta, false)?;
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)
            .with_context(|| format!("bind daemon socket {}", sock_path.display()))?;
        fs::set_permissions(&sock_path, Permissions::from_mode(0o600))
            .with_context(|| format!("chmod daemon socket {}", sock_path.display()))?;
        listener.set_nonblocking(true)?;
        let idle_timeout = read_idle_timeout();
        let state = Arc::new(ServerState {
            runtime,
            meta,
            socket_path: sock_path,
            meta_path: meta_file,
            command_lock: Mutex::new(()),
            active_runs: AtomicUsize::new(0),
            last_activity: Mutex::new(Instant::now()),
            shutdown: AtomicBool::new(false),
        });
        let raw_fd = listener.as_raw_fd();
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        loop {
            reap_finished_workers(&mut workers);
            if state.shutdown.load(Ordering::Acquire) || SHUTDOWN_SIGNALED.load(Ordering::Acquire) {
                break;
            }
            if state.active_runs.load(Ordering::Acquire) == 0
                && state.last_activity.lock().elapsed() >= idle_timeout
            {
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
                    if !verify_peer_uid(&stream) {
                        drop(stream);
                        continue;
                    }
                    *state.last_activity.lock() = Instant::now();
                    let worker_state = Arc::clone(&state);
                    workers.push(thread::spawn(move || {
                        handle_client(worker_state, stream);
                    }));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
                Err(_) => break,
            }
        }
        drop(listener);
        for handle in workers {
            let _ = handle.join();
        }
        let _drain_guard = state.command_lock.lock();
        let socket_to_remove = state.socket_path.clone();
        let meta_to_remove = state.meta_path.clone();
        let _ = state.runtime.flush_state();
        drop(_drain_guard);
        drop(state);
        let _ = fs::remove_file(&socket_to_remove);
        let _ = fs::remove_file(&meta_to_remove);
        Ok(())
    }

    fn reap_finished_workers(workers: &mut Vec<JoinHandle<()>>) {
        let mut idx = 0usize;
        while idx < workers.len() {
            if workers[idx].is_finished() {
                let _ = workers.swap_remove(idx).join();
            } else {
                idx += 1;
            }
        }
    }

    extern "C" fn handle_shutdown_signal(_sig: c_int) {
        SHUTDOWN_SIGNALED.store(true, Ordering::Release);
    }

    fn install_shutdown_handlers() {
        let mut action: sigaction = unsafe { mem::zeroed() };
        action.sa_sigaction = handle_shutdown_signal as *const () as usize;
        unsafe {
            sigemptyset(&mut action.sa_mask);
            libc::sigaction(SIGTERM, &action, std::ptr::null_mut());
            libc::sigaction(SIGINT, &action, std::ptr::null_mut());
        }
    }

    fn verify_peer_uid(stream: &UnixStream) -> bool {
        let expected = unsafe { libc::geteuid() };
        peer_uid(stream).is_some_and(|uid| uid == expected)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn peer_uid(stream: &UnixStream) -> Option<u32> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast::<c_void>(),
                &mut len,
            )
        };
        (rc == 0).then_some(cred.uid)
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn peer_uid(stream: &UnixStream) -> Option<u32> {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        (rc == 0).then_some(uid)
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
            ClientRequest::Flush => {
                let _cmd_guard = state.command_lock.lock();
                let resp = match state.runtime.flush_state() {
                    Ok(flushed) => CommandResponse {
                        ok: true,
                        exit_code: 0,
                        output_json: Some(if flushed { "true" } else { "false" }.to_string()),
                        run_exec: None,
                        daemon_pid: state.meta.pid,
                        error: None,
                    },
                    Err(err) => CommandResponse {
                        ok: false,
                        exit_code: 1,
                        output_json: None,
                        run_exec: None,
                        daemon_pid: state.meta.pid,
                        error: Some(format!("{err:#}")),
                    },
                };
                let _ = write_frame(&mut stream, &ServerFrame::Finished(resp));
            }
            ClientRequest::Run {
                cli_args,
                cwd,
                stream_events,
            } => {
                if state.shutdown.load(Ordering::Acquire) {
                    return;
                }
                state.active_runs.fetch_add(1, Ordering::AcqRel);
                let _active_guard = ActiveRunGuard(&state);
                let _cmd_guard = state.command_lock.lock();
                *state.last_activity.lock() = Instant::now();
                let writer = Arc::new(Mutex::new(stream));
                let resp = execute_daemon_request(
                    &state,
                    &cli_args,
                    Path::new(&cwd),
                    stream_events,
                    &writer,
                );
                let _ = write_frame(&mut *writer.lock(), &ServerFrame::Finished(resp));
            }
        }
    }

    fn execute_daemon_request(
        state: &ServerState,
        cli_args: &[String],
        cwd: &Path,
        stream_events: bool,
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
        let progress = if stream_events {
            let event_writer = Arc::clone(writer);
            ProgressReporter::with_sink(Arc::new(move |event| {
                let _ = write_frame(&mut *event_writer.lock(), &ServerFrame::Event(event));
            }))
        } else {
            ProgressReporter::disabled()
        };
        if let Command::Run { target, args } = &parsed.command {
            return match prepare_daemon_run(
                &state.runtime,
                &parsed,
                target,
                args,
                cwd,
                &progress,
                start,
            ) {
                Ok((output, run_exec)) => CommandResponse {
                    ok: output.ok,
                    exit_code: u8::from(!output.ok),
                    output_json: serde_json::to_string(&output).ok(),
                    run_exec,
                    daemon_pid: state.meta.pid,
                    error: output.error,
                },
                Err(err) => {
                    let output = failed_output_from_error("run", &err);
                    CommandResponse {
                        ok: false,
                        exit_code: 1,
                        output_json: serde_json::to_string(&output).ok(),
                        run_exec: None,
                        daemon_pid: state.meta.pid,
                        error: output.error,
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
                let output = failed_output_from_error(command_name(&parsed.command), &err);
                CommandResponse {
                    ok: false,
                    exit_code: 1,
                    output_json: serde_json::to_string(&output).ok(),
                    run_exec: None,
                    daemon_pid: state.meta.pid,
                    error: output.error,
                }
            }
        }
    }

    type PreparedRunExec = Option<(String, Vec<String>, Vec<String>)>;

    fn prepare_daemon_run(
        runtime: &WorkspaceRuntime,
        args: &CliArgs,
        target: &str,
        run_args: &[String],
        cwd: &Path,
        progress: &ProgressReporter,
        start: Instant,
    ) -> Result<(CommandOutput, PreparedRunExec)> {
        progress.set_phase(BuildPhase::Resolving);
        let session = runtime.begin_command(args, progress.clone())?;
        let current_pkg = infer_current_package(&runtime.root_repo_dir, cwd);
        let (mut output, run_exec) = match session.prepare_executable(target, &current_pkg) {
            Ok((prog_path, fixed_args, output)) => (
                output,
                Some((
                    prog_path.to_string_lossy().to_string(),
                    fixed_args,
                    run_args.to_vec(),
                )),
            ),
            Err(err) => (failed_output_from_error("run", &err), None),
        };
        commit_session_state(&session, &args.command, &output)?;
        session.finalize_stats(&mut output.stats, start);
        Ok((output, run_exec))
    }

    fn query_live_daemon(repo_root: &Path) -> Option<DaemonMeta> {
        let meta = read_meta(&meta_path(repo_root))?;
        let mut stream = UnixStream::connect(&meta.socket_path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        write_frame(&mut stream, &ClientRequest::Status).ok()?;
        let ServerFrame::Finished(resp) = read_frame::<ServerFrame>(&mut stream).ok()? else {
            return None;
        };
        if !resp.ok || resp.daemon_pid != meta.pid {
            return None;
        }
        Some(meta)
    }

    fn stop_daemon_inner(repo_root: &Path) -> Result<bool> {
        if !daemon_lock_held(repo_root) {
            cleanup_stale_files(repo_root);
            return Ok(false);
        }
        let meta = read_meta(&meta_path(repo_root));
        let stored_pid = meta.as_ref().map(|item| item.pid);
        let sock_path = meta
            .as_ref()
            .map(|item| PathBuf::from(&item.socket_path))
            .or_else(|| compute_socket_path(repo_root).ok());
        let mut sent_stop = false;
        if let Some(path) = &sock_path
            && let Ok(mut stream) = UnixStream::connect(path)
        {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            if write_frame(&mut stream, &ClientRequest::Stop).is_ok() {
                let _ = read_frame::<ServerFrame>(&mut stream);
                sent_stop = true;
            }
        }
        if !sent_stop
            && daemon_lock_held(repo_root)
            && let Some(pid) = stored_pid
            && pid > 1
            && pid <= i32::MAX as u32
        {
            unsafe {
                libc::kill(pid as i32, SIGTERM);
            }
            sent_stop = true;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !daemon_lock_held(repo_root) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        cleanup_stale_files(repo_root);
        Ok(sent_stop)
    }

    fn try_lock_daemon(repo_root: &Path) -> Result<Option<File>> {
        let path = lock_path(repo_root);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open daemon lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("lock {}", path.display()))
            }
        }
    }

    fn daemon_lock_held(repo_root: &Path) -> bool {
        let path = lock_path(repo_root);
        if !path.exists() {
            return false;
        }
        matches!(try_lock_daemon(repo_root), Ok(None))
    }

    fn cleanup_stale_files(repo_root: &Path) {
        if let Some(meta) = read_meta(&meta_path(repo_root)) {
            let _ = fs::remove_file(&meta.socket_path);
        }
        if let Ok(path) = compute_socket_path(repo_root) {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_file(meta_path(repo_root));
    }

    fn compute_socket_path(repo_root: &Path) -> Result<PathBuf> {
        let digest = sha256_bytes(repo_root.as_os_str().as_bytes());
        let file_name = format!("{}.sock", &digest[..16]);
        let fallback_dir = PathBuf::from(format!("/tmp/weld-{}", unsafe { libc::geteuid() }));
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .filter(|raw| !raw.is_empty())
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("weld"))
            .filter(|dir| dir.join(&file_name).as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES)
            .unwrap_or(fallback_dir);
        ensure_private_cache_dir(&runtime_dir)?;
        let sock_path = runtime_dir.join(file_name);
        if sock_path.as_os_str().len() > MAX_UNIX_SOCKET_PATH_BYTES {
            bail!(
                "daemon socket path exceeds Unix limit: {}",
                sock_path.display()
            );
        }
        Ok(sock_path)
    }

    fn lock_path(repo_root: &Path) -> PathBuf {
        repo_root.join("weld-out").join(LOCK_NAME)
    }

    fn meta_path(repo_root: &Path) -> PathBuf {
        repo_root.join("weld-out").join(META_NAME)
    }

    fn meta_matches(live: &DaemonMeta, expected: &DaemonMeta) -> bool {
        live.exe_path == expected.exe_path
            && live.exe_mtime_secs == expected.exe_mtime_secs
            && live.exe_mtime_nanos == expected.exe_mtime_nanos
            && live.exe_size == expected.exe_size
            && live.version == expected.version
            && live.env_fingerprint == expected.env_fingerprint
    }

    fn current_exe_meta(sock_path: &Path) -> Result<DaemonMeta> {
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
            socket_path: sock_path.to_string_lossy().to_string(),
            env_fingerprint: compute_env_fingerprint(),
        })
    }

    fn compute_env_fingerprint() -> String {
        let keys = [
            "WELD_CACHE_DIR",
            "WELD_DOWNLOAD_CACHE",
            "WELD_WATCHER",
            "HOME",
            "XDG_CACHE_HOME",
        ];
        let mut encoded = Vec::new();
        for key in keys {
            encoded.extend_from_slice(key.as_bytes());
            encoded.push(b'=');
            if let Some(val) = env::var_os(key) {
                encoded.push(1);
                encoded.extend_from_slice(val.as_bytes());
            } else {
                encoded.push(0);
            }
            encoded.push(0);
        }
        sha256_bytes(&encoded)
    }

    fn read_idle_timeout() -> Duration {
        let secs = env::var("WELD_DAEMON_IDLE_SECS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(DEFAULT_IDLE_SECS);
        Duration::from_secs(secs.max(1))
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
