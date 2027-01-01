use std::env;
use std::fs;
use std::fs::Permissions;
use std::io::Error as IoError;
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
use libc::MSG_DONTWAIT;
use libc::MSG_PEEK;
use libc::POLLERR;
use libc::POLLHUP;
use libc::POLLIN;
use libc::SIGINT;
use libc::SIGTERM;
use libc::c_int;
use libc::c_void;
use libc::pollfd;
use libc::sigaction;
use libc::sigemptyset;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::changes::WatchWaitStatus;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::progress::ProgressReporter;
use crate::daemon::paths::cleanup_stale_files;
use crate::daemon::paths::current_exe_meta;
use crate::daemon::paths::meta_path;
use crate::daemon::paths::prepare_socket_path;
use crate::daemon::paths::try_lock_daemon;
use crate::daemon::paths::write_lock_pid;
use crate::daemon::protocol::ClientRequest;
use crate::daemon::protocol::CommandResponse;
use crate::daemon::protocol::DaemonMeta;
use crate::daemon::protocol::ServerFrame;
use crate::daemon::protocol::read_frame;
use crate::daemon::protocol::write_frame;
use crate::daemon::supports_daemon_command;
use crate::engine::WorkspaceRuntime;
use crate::engine::commands::command_name;
use crate::engine::commands::failed_output_from_error;
use crate::engine::execute_on_runtime;
use crate::engine::prepare_run_on_runtime;
use crate::fs_util::atomic_write_bytes;
use crate::repo::load_effective_storage_config;
use crate::repo::user_config_path;

const DEFAULT_IDLE_SECS: u64 = 1800;
const POLL_INTERVAL_MS: i32 = 200;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);
const AUTO_SWEEP_IDLE: Duration = Duration::from_secs(60);
const AUTO_SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const WATCH_WAIT_TIMEOUT: Duration = Duration::from_secs(3600);

static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);

struct ServerState {
    runtime: WorkspaceRuntime,
    meta: DaemonMeta,
    socket_path: PathBuf,
    meta_path: PathBuf,
    command_lock: Mutex<()>,
    active_runs: AtomicUsize,
    active_watchers: AtomicUsize,
    last_activity: Mutex<Instant>,
    last_sweep: Mutex<Option<Instant>>,
    sweep_running: AtomicBool,
    shutdown: AtomicBool,
}

impl ServerState {
    fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || SHUTDOWN_SIGNALED.load(Ordering::Acquire)
    }
}

struct ActiveActivityGuard<'a> {
    counter: &'a AtomicUsize,
    last_activity: &'a Mutex<Instant>,
}

impl<'a> ActiveActivityGuard<'a> {
    fn enter(counter: &'a AtomicUsize, last_activity: &'a Mutex<Instant>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        *last_activity.lock() = Instant::now();
        Self {
            counter,
            last_activity,
        }
    }
}

impl Drop for ActiveActivityGuard<'_> {
    fn drop(&mut self) {
        *self.last_activity.lock() = Instant::now();
        self.counter.fetch_sub(1, Ordering::AcqRel);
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
    let Some(mut daemon_lock) = try_lock_daemon(repo_root)? else {
        return Ok(());
    };
    write_lock_pid(&mut daemon_lock);
    cleanup_stale_files(repo_root);
    let meta_file = meta_path(repo_root);
    SHUTDOWN_SIGNALED.store(false, Ordering::Release);
    install_shutdown_handlers();
    let runtime = WorkspaceRuntime::open(repo_root, true, None)?;
    let sock_path = prepare_socket_path(repo_root)?;
    let listener = bind_daemon_socket(&sock_path)?;
    let meta = match write_daemon_meta(&meta_file, &sock_path) {
        Ok(meta) => meta,
        Err(err) => {
            let _ = fs::remove_file(&sock_path);
            return Err(err);
        }
    };
    let idle_timeout = read_idle_timeout();
    let state = Arc::new(ServerState {
        runtime,
        meta,
        socket_path: sock_path,
        meta_path: meta_file,
        command_lock: Mutex::new(()),
        active_runs: AtomicUsize::new(0),
        active_watchers: AtomicUsize::new(0),
        last_activity: Mutex::new(Instant::now()),
        last_sweep: Mutex::new(None),
        sweep_running: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
    });
    let raw_fd = listener.as_raw_fd();
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        reap_finished_workers(&mut workers);
        if state.is_shutting_down() {
            break;
        }
        if state.active_runs.load(Ordering::Acquire) == 0
            && state.active_watchers.load(Ordering::Acquire) == 0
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
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    state.shutdown.store(true, Ordering::Release);
    drop(listener);
    for handle in workers {
        let _ = handle.join();
    }
    let socket_to_remove = state.socket_path.clone();
    let meta_to_remove = state.meta_path.clone();
    let _ = state.runtime.flush_state();
    drop(state);
    let _ = fs::remove_file(&socket_to_remove);
    let _ = fs::remove_file(&meta_to_remove);
    Ok(())
}

fn bind_daemon_socket(sock_path: &Path) -> Result<UnixListener> {
    let _ = fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path)
        .with_context(|| format!("bind daemon socket {}", sock_path.display()))?;
    let init = fs::set_permissions(sock_path, Permissions::from_mode(0o600))
        .with_context(|| format!("chmod daemon socket {}", sock_path.display()))
        .and_then(|()| listener.set_nonblocking(true).map_err(Into::into));
    if let Err(err) = init {
        let _ = fs::remove_file(sock_path);
        return Err(err);
    }
    Ok(listener)
}

fn write_daemon_meta(meta_file: &Path, sock_path: &Path) -> Result<DaemonMeta> {
    let meta = current_exe_meta(sock_path)?;
    let encoded_meta = serde_json::to_vec_pretty(&meta)?;
    atomic_write_bytes(meta_file, &encoded_meta, false)?;
    Ok(meta)
}

fn maybe_spawn_idle_sweep(state: &Arc<ServerState>, workers: &mut Vec<JoinHandle<()>>) {
    if state.sweep_running.load(Ordering::Acquire) {
        return;
    }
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
        *state.last_sweep.lock() = Some(Instant::now());
        return;
    }
    if state.sweep_running.swap(true, Ordering::AcqRel) {
        return;
    }
    let sweep_state = Arc::clone(state);
    workers.push(thread::spawn(move || {
        let _guard = SweepRunningGuard(&sweep_state.sweep_running);
        let max_age = Duration::from_secs(u64::from(stale_days) * 86_400);
        let cancel = || {
            sweep_state.is_shutting_down() || sweep_state.active_runs.load(Ordering::Acquire) > 0
        };
        let _cmd_guard = sweep_state.command_lock.lock();
        if cancel() {
            return;
        }
        let _ = sweep_state
            .runtime
            .local_cache
            .sweep_stale(max_age, &cancel);
        if !cancel() {
            *sweep_state.last_sweep.lock() = Some(Instant::now());
        }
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

fn install_shutdown_handlers() {
    let mut action: sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handle_shutdown_signal as *const () as usize;
    unsafe {
        sigemptyset(&mut action.sa_mask);
        libc::sigaction(SIGTERM, &action, ptr::null_mut());
        libc::sigaction(SIGINT, &action, ptr::null_mut());
    }
}

extern "C" fn handle_shutdown_signal(_sig: c_int) {
    SHUTDOWN_SIGNALED.store(true, Ordering::Release);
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
    let _ = stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT));
    let Ok(request) = read_frame::<ClientRequest>(&mut stream) else {
        return;
    };
    match request {
        ClientRequest::Status | ClientRequest::Stop => {
            if matches!(request, ClientRequest::Stop) {
                state.shutdown.store(true, Ordering::Release);
            }
            let _ = write_frame(
                &mut stream,
                &ServerFrame::Finished(CommandResponse::ok(state.meta.pid, None)),
            );
        }
        ClientRequest::Flush => {
            let _active_guard =
                ActiveActivityGuard::enter(&state.active_runs, &state.last_activity);
            let _cmd_guard = state.command_lock.lock();
            let frame = match state.runtime.flush_state() {
                Ok(flushed) => ServerFrame::Flushed(flushed),
                Err(err) => ServerFrame::Finished(CommandResponse::err(
                    state.meta.pid,
                    1,
                    format!("{err:#}"),
                )),
            };
            let _ = write_frame(&mut stream, &frame);
        }
        ClientRequest::WaitChanges { debounce_ms } => {
            handle_wait_changes(&state, &mut stream, debounce_ms);
        }
        ClientRequest::Run {
            cli_args,
            cwd,
            stream_events,
        } => {
            if state.is_shutting_down() {
                return;
            }
            let _active_guard =
                ActiveActivityGuard::enter(&state.active_runs, &state.last_activity);
            let _cmd_guard = state.command_lock.lock();
            if state.is_shutting_down() {
                return;
            }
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
    if !supports_daemon_command(&parsed.command) {
        return CommandResponse::err(
            state.meta.pid,
            2,
            format!(
                "command '{}' is not supported by the daemon",
                command_name(&parsed.command)
            ),
        );
    }
    let progress = if stream_events {
        let event_writer = Arc::clone(writer);
        ProgressReporter::with_sink(Arc::new(move |event| {
            let _ = write_frame(&mut *event_writer.lock(), &ServerFrame::Event(event));
        }))
    } else {
        ProgressReporter::disabled()
    };
    let result = match &parsed.command {
        Command::Run { .. } => {
            prepare_run_on_runtime(&state.runtime, &parsed, cwd, &progress, start)
        }
        _ => execute_on_runtime(&state.runtime, &parsed, cwd, &progress, start)
            .map(|output| (output, None)),
    };
    match result {
        Ok((output, run_exec)) => CommandResponse::from_output(state.meta.pid, output, run_exec),
        Err(err) => CommandResponse::from_output(
            state.meta.pid,
            failed_output_from_error(command_name(&parsed.command), &err),
            None,
        ),
    }
}

fn handle_wait_changes(state: &ServerState, stream: &mut UnixStream, debounce_ms: u64) {
    let _guard = ActiveActivityGuard::enter(&state.active_watchers, &state.last_activity);
    let debounce = Duration::from_millis(debounce_ms);
    let timeout = WATCH_WAIT_TIMEOUT.max(debounce.saturating_mul(2));
    let cancel = AtomicBool::new(false);
    let done = (Mutex::new(false), Condvar::new());
    let poll_slice = Duration::from_millis(POLL_INTERVAL_MS as u64);
    let status = thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let result = loop {
                match state
                    .runtime
                    .change_source
                    .wait_for_changes(debounce, timeout, &cancel)
                {
                    WatchWaitStatus::Timeout => continue,
                    other => break other,
                }
            };
            *done.0.lock() = true;
            done.1.notify_one();
            result
        });
        let mut finished = done.0.lock();
        while !*finished {
            if state.is_shutting_down() || client_disconnected(stream) {
                cancel.store(true, Ordering::Release);
                break;
            }
            let _ = done.1.wait_for(&mut finished, poll_slice);
        }
        drop(finished);
        watcher.join().unwrap_or(WatchWaitStatus::Cancelled)
    });
    if state.is_shutting_down() {
        let _ = write_frame(stream, &ServerFrame::Shutdown);
        return;
    }
    match status {
        WatchWaitStatus::Changed => {
            let _ = write_frame(stream, &ServerFrame::WatchChanged);
        }
        WatchWaitStatus::Unsupported => {
            let _ = write_frame(
                stream,
                &ServerFrame::Finished(CommandResponse::err(
                    state.meta.pid,
                    1,
                    "OS filesystem watcher is unavailable for --watch".to_string(),
                )),
            );
        }
        WatchWaitStatus::Cancelled | WatchWaitStatus::Timeout => {}
    }
}

fn client_disconnected(stream: &UnixStream) -> bool {
    let mut pfd = pollfd {
        fd: stream.as_raw_fd(),
        events: POLLIN | POLLHUP | POLLERR,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
    if ready <= 0 {
        return false;
    }
    if pfd.revents & (POLLHUP | POLLERR) != 0 {
        return true;
    }
    if pfd.revents & POLLIN != 0 {
        let mut byte = [0u8; 1];
        let peeked = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                byte.as_mut_ptr().cast::<c_void>(),
                1,
                MSG_PEEK | MSG_DONTWAIT,
            )
        };
        return peeked == 0
            || (peeked < 0
                && !matches!(
                    IoError::last_os_error().kind(),
                    ErrorKind::WouldBlock | ErrorKind::Interrupted
                ));
    }
    false
}

fn read_idle_timeout() -> Duration {
    let secs = env::var("WELD_DAEMON_IDLE_SECS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_IDLE_SECS);
    Duration::from_secs(secs.max(1))
}
