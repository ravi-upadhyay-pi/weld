use std::env;
use std::fs;
use std::fs::Permissions;
use std::io::ErrorKind;
use std::mem;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use libc::POLLIN;
use libc::SIGINT;
use libc::SIGTERM;
use libc::c_int;
#[cfg(any(target_os = "linux", target_os = "android"))]
use libc::c_void;
use libc::pollfd;
use libc::sigaction;
use libc::sigemptyset;
use parking_lot::Mutex;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::progress::BuildPhase;
use crate::cli::progress::ProgressReporter;
use crate::daemon::paths::compute_socket_path;
use crate::daemon::paths::current_exe_meta;
use crate::daemon::paths::meta_path;
use crate::daemon::paths::try_lock_daemon;
use crate::daemon::protocol::ClientRequest;
use crate::daemon::protocol::CommandResponse;
use crate::daemon::protocol::DaemonMeta;
use crate::daemon::protocol::ServerFrame;
use crate::daemon::protocol::read_frame;
use crate::daemon::protocol::write_frame;
use crate::engine::WorkspaceRuntime;
use crate::engine::commands::command_name;
use crate::engine::commands::failed_output_from_error;
use crate::engine::commit_session_state;
use crate::engine::execute_on_runtime;
use crate::fs_util::atomic_write_bytes;
use crate::model::CommandOutput;
use crate::model::label::infer_current_package;
use crate::repo::load_effective_storage_config;
use crate::repo::user_config_path;

const DEFAULT_IDLE_SECS: u64 = 1800;
const POLL_INTERVAL_MS: i32 = 200;
const AUTO_SWEEP_IDLE: Duration = Duration::from_secs(60);
const AUTO_SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 3600);

static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);

type PreparedRunExec = Option<(String, Vec<String>, Vec<String>)>;

struct ServerState {
    runtime: WorkspaceRuntime,
    meta: DaemonMeta,
    socket_path: PathBuf,
    meta_path: PathBuf,
    command_lock: Mutex<()>,
    active_runs: AtomicUsize,
    last_activity: Mutex<Instant>,
    last_sweep: Mutex<Option<Instant>>,
    sweep_running: AtomicBool,
    shutdown: AtomicBool,
}

struct ActiveRunGuard<'a>(&'a ServerState);

impl Drop for ActiveRunGuard<'_> {
    fn drop(&mut self) {
        *self.0.last_activity.lock() = Instant::now();
        self.0.active_runs.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SweepRunningGuard<'a>(&'a AtomicBool);

impl Drop for SweepRunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(super) fn serve_daemon(repo_root: &Path) -> Result<()> {
    let out_dir = repo_root.join("weld-out");
    fs::create_dir_all(&out_dir)?;
    let Some(_daemon_lock) = try_lock_daemon(repo_root)? else {
        return Ok(());
    };
    let meta_file = meta_path(repo_root);
    let _ = fs::remove_file(&meta_file);
    SHUTDOWN_SIGNALED.store(false, Ordering::Release);
    install_shutdown_handlers();
    let runtime = WorkspaceRuntime::open(repo_root, true, None)?;
    let sock_path = compute_socket_path(repo_root)?;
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
        last_sweep: Mutex::new(None),
        sweep_running: AtomicBool::new(false),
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
        maybe_spawn_idle_sweep(&state, &mut workers);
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

fn maybe_spawn_idle_sweep(state: &Arc<ServerState>, workers: &mut Vec<JoinHandle<()>>) {
    if state.active_runs.load(Ordering::Acquire) > 0 {
        return;
    }
    if state.last_activity.lock().elapsed() < AUTO_SWEEP_IDLE {
        return;
    }
    if state
        .last_sweep
        .lock()
        .is_some_and(|prev| prev.elapsed() < AUTO_SWEEP_INTERVAL)
    {
        return;
    }
    let stale_days = state.runtime.resolved_storage_config().unwrap_or_else(|| {
        load_effective_storage_config(&state.runtime.root_repo_dir, user_config_path().as_deref())
            .map(|cfg| cfg.stale_cas_days)
            .unwrap_or(0)
    });
    if stale_days == 0 {
        return;
    }
    if state.sweep_running.swap(true, Ordering::AcqRel) {
        return;
    }
    *state.last_sweep.lock() = Some(Instant::now());
    let sweep_state = Arc::clone(state);
    workers.push(thread::spawn(move || {
        let _guard = SweepRunningGuard(&sweep_state.sweep_running);
        let max_age = Duration::from_secs(u64::from(stale_days) * 86_400);
        let cancel = || {
            sweep_state.shutdown.load(Ordering::Acquire)
                || sweep_state.active_runs.load(Ordering::Acquire) > 0
        };
        let _ = sweep_state
            .runtime
            .local_cache
            .sweep_stale(max_age, &cancel);
    }));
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
        libc::sigaction(SIGTERM, &action, ptr::null_mut());
        libc::sigaction(SIGINT, &action, ptr::null_mut());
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
                &ServerFrame::Finished(CommandResponse::ok(state.meta.pid, None)),
            );
        }
        ClientRequest::Stop => {
            state.shutdown.store(true, Ordering::Release);
            let _ = write_frame(
                &mut stream,
                &ServerFrame::Finished(CommandResponse::ok(state.meta.pid, None)),
            );
        }
        ClientRequest::Flush => {
            let _cmd_guard = state.command_lock.lock();
            let resp = match state.runtime.flush_state() {
                Ok(flushed) => CommandResponse::ok(
                    state.meta.pid,
                    Some(if flushed { "true" } else { "false" }.to_string()),
                ),
                Err(err) => CommandResponse::err(state.meta.pid, 1, format!("{err:#}")),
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
            let resp =
                execute_daemon_request(&state, &cli_args, Path::new(&cwd), stream_events, &writer);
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
        Err(err) => return CommandResponse::err(state.meta.pid, 2, err.to_string()),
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
            Ok((output, run_exec)) => {
                CommandResponse::from_output(state.meta.pid, output, run_exec)
            }
            Err(err) => CommandResponse::from_output(
                state.meta.pid,
                failed_output_from_error("run", &err),
                None,
            ),
        };
    }
    match execute_on_runtime(&state.runtime, &parsed, cwd, &progress, start) {
        Ok(output) => CommandResponse::from_output(state.meta.pid, output, None),
        Err(err) => CommandResponse::from_output(
            state.meta.pid,
            failed_output_from_error(command_name(&parsed.command), &err),
            None,
        ),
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

fn read_idle_timeout() -> Duration {
    let secs = env::var("WELD_DAEMON_IDLE_SECS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_IDLE_SECS);
    Duration::from_secs(secs.max(1))
}
