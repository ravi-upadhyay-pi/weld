use std::env;
use std::fs;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command as ProcessCommand;
use std::process::Stdio;
use std::ptr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use libc::POLLERR;
use libc::POLLHUP;
use libc::POLLIN;
use libc::SIGTERM;
use libc::pollfd;
use serde_json::json;

use crate::cli::DaemonCommand;
use crate::cli::progress::ProgressReporter;
use crate::daemon::DaemonWaitResult;
use crate::daemon::paths::cleanup_stale_files;
use crate::daemon::paths::current_exe_meta;
use crate::daemon::paths::daemon_lock_held;
use crate::daemon::paths::lock_path;
use crate::daemon::paths::meta_matches;
use crate::daemon::paths::meta_path;
use crate::daemon::paths::read_lock_pid;
use crate::daemon::paths::read_meta;
use crate::daemon::paths::socket_path;
use crate::daemon::protocol::ClientRequest;
use crate::daemon::protocol::CommandResponse;
use crate::daemon::protocol::DaemonMeta;
use crate::daemon::protocol::ServerFrame;
use crate::daemon::protocol::read_frame;
use crate::daemon::protocol::write_frame;
use crate::daemon::server::serve_daemon;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const WATCH_POLL_TIMEOUT_MS: i32 = 200;
const WATCH_RETRY_BACKOFF_MS: i32 = 200;

enum RunAttemptError {
    Retryable(Error),
    Fatal(Error),
}

pub(super) fn handle_daemon_command(
    command: &DaemonCommand,
    repo_root: &Path,
    json_out: bool,
) -> Result<u8> {
    let canonical = fs::canonicalize(repo_root)?;
    match command {
        DaemonCommand::Start => {
            let expected = current_exe_meta(Path::new(""))?;
            let meta = ensure_daemon(&canonical, &expected)?;
            print_daemon_running(&meta, false, json_out);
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
            if let Some(meta) = query_live_daemon(&canonical) {
                print_daemon_running(&meta, true, json_out);
            } else if json_out {
                println!("{}", json!({"ok": true, "running": false}));
            } else {
                println!("Daemon not running");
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
    let mut cached_sock = matching_socket_path(&canonical, &expected);
    let mut retries_left = if cached_sock.is_some() { 2 } else { 1 };
    loop {
        let sock_path = match cached_sock.take() {
            Some(path) => path,
            None => PathBuf::from(ensure_daemon(&canonical, &expected)?.socket_path),
        };
        match try_run_once(&sock_path, &req, progress) {
            Ok(resp) => return Ok(resp),
            Err(RunAttemptError::Retryable(_)) if retries_left > 0 => {
                retries_left -= 1;
                progress.reset();
            }
            Err(RunAttemptError::Retryable(err) | RunAttemptError::Fatal(err)) => return Err(err),
        }
    }
}

pub(super) fn stop_if_running(repo_root: &Path) -> Result<()> {
    if !meta_path(repo_root).exists() && !lock_path(repo_root).exists() {
        return Ok(());
    }
    let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    stop_daemon_inner(&canonical)?;
    Ok(())
}

pub(super) fn flush_if_running(repo_root: &Path) -> Result<bool> {
    let Ok(canonical) = fs::canonicalize(repo_root) else {
        return Ok(false);
    };
    if !daemon_lock_held(&canonical) {
        return Ok(false);
    }
    let meta = read_meta(&meta_path(&canonical));
    let path = resolve_socket_path(&canonical, meta.as_ref());
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return Ok(false);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    write_frame(&mut stream, &ClientRequest::Flush)?;
    match read_frame::<ServerFrame>(&mut stream)? {
        ServerFrame::Flushed(flushed) => Ok(flushed),
        ServerFrame::Finished(resp) if !resp.ok => {
            bail!("{}", resp.error.as_deref().unwrap_or("daemon flush failed"))
        }
        _ => bail!("unexpected daemon flush response"),
    }
}

pub(super) fn wait_for_changes_via_daemon(
    repo_root: &Path,
    debounce_ms: u64,
    cancel: &AtomicBool,
) -> Result<DaemonWaitResult> {
    let canonical = fs::canonicalize(repo_root)?;
    let expected = current_exe_meta(Path::new(""))?;
    let mut retried = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(DaemonWaitResult::Cancelled);
        }
        let wait_result = match matching_socket_path(&canonical, &expected) {
            Some(path) => try_wait_once(&path, debounce_ms, cancel)?,
            None => None,
        };
        match wait_result {
            Some(result) => return Ok(result),
            None if retried => return Ok(DaemonWaitResult::Changed),
            None => {
                retried = true;
                if sleep_interruptible(WATCH_RETRY_BACKOFF_MS, cancel) {
                    return Ok(DaemonWaitResult::Cancelled);
                }
            }
        }
    }
}

fn try_wait_once(
    sock_path: &Path,
    debounce_ms: u64,
    cancel: &AtomicBool,
) -> Result<Option<DaemonWaitResult>> {
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return Ok(None);
    };
    if write_frame(&mut stream, &ClientRequest::WaitChanges { debounce_ms }).is_err() {
        return Ok(None);
    }
    let raw_fd = stream.as_raw_fd();
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(Some(DaemonWaitResult::Cancelled));
        }
        let mut pfd = pollfd {
            fd: raw_fd,
            events: POLLIN | POLLHUP | POLLERR,
            revents: 0,
        };
        // `poll` surfaces `EINTR` immediately when a signal handler omits `SA_RESTART`.
        let ready = unsafe { libc::poll(&mut pfd, 1, WATCH_POLL_TIMEOUT_MS) };
        if ready == 0 {
            continue;
        }
        if ready < 0 {
            if IoError::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return Ok(None);
        }
        match read_frame::<ServerFrame>(&mut stream) {
            Ok(ServerFrame::WatchChanged) => return Ok(Some(DaemonWaitResult::Changed)),
            Ok(ServerFrame::Shutdown) => return Ok(None),
            Ok(ServerFrame::Finished(resp)) if !resp.ok => {
                bail!("{}", resp.error.as_deref().unwrap_or("daemon watch failed"));
            }
            Ok(ServerFrame::Event(_) | ServerFrame::Flushed(_) | ServerFrame::Finished(_)) => {}
            Err(err) if is_retryable_daemon_error(&err) => return Ok(None),
            Err(err) => return Err(err),
        }
    }
}

fn sleep_interruptible(duration_ms: i32, cancel: &AtomicBool) -> bool {
    let _ = unsafe { libc::poll(ptr::null_mut(), 0, duration_ms) };
    cancel.load(Ordering::Acquire)
}

fn try_run_once(
    sock_path: &Path,
    req: &ClientRequest,
    progress: &ProgressReporter,
) -> Result<CommandResponse, RunAttemptError> {
    let mut stream = UnixStream::connect(sock_path)
        .with_context(|| format!("connect daemon socket {}", sock_path.display()))
        .map_err(classify_pre_execution_error)?;
    write_frame(&mut stream, req).map_err(classify_pre_execution_error)?;
    let mut first_frame = true;
    loop {
        let frame: ServerFrame = match read_frame(&mut stream) {
            Ok(frame) => frame,
            Err(err) if first_frame => {
                return Err(classify_pre_execution_error(
                    err.context("read initial daemon response frame"),
                ));
            }
            Err(err) => return Err(RunAttemptError::Fatal(err)),
        };
        first_frame = false;
        match frame {
            ServerFrame::Event(event) => progress.emit(event),
            ServerFrame::Finished(resp) => return Ok(resp),
            ServerFrame::Flushed(_) | ServerFrame::WatchChanged | ServerFrame::Shutdown => {
                return Err(RunAttemptError::Fatal(anyhow!(
                    "unexpected daemon control frame during command execution"
                )));
            }
        }
    }
}

fn classify_pre_execution_error(err: Error) -> RunAttemptError {
    if is_retryable_daemon_error(&err) {
        RunAttemptError::Retryable(err)
    } else {
        RunAttemptError::Fatal(err)
    }
}

fn print_daemon_running(meta: &DaemonMeta, show_version: bool, json_out: bool) {
    if json_out {
        println!("{}", json!({"ok": true, "running": true, "meta": meta}));
    } else if show_version {
        println!(
            "Daemon running (pid {}, version {})",
            meta.pid, meta.version
        );
    } else {
        println!("Daemon running (pid {})", meta.pid);
    }
}

fn resolve_socket_path(repo_root: &Path, meta: Option<&DaemonMeta>) -> PathBuf {
    meta.map(|item| PathBuf::from(&item.socket_path))
        .unwrap_or_else(|| socket_path(repo_root))
}

fn is_retryable_daemon_error(err: &Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<IoError>().is_some_and(|io_err| {
            matches!(
                io_err.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::NotFound
            )
        })
    })
}

fn matching_socket_path(repo_root: &Path, expected: &DaemonMeta) -> Option<PathBuf> {
    read_meta(&meta_path(repo_root))
        .filter(|meta| meta_matches(meta, expected))
        .map(|meta| PathBuf::from(meta.socket_path))
}

fn ensure_daemon(repo_root: &Path, expected: &DaemonMeta) -> Result<DaemonMeta> {
    if let Some(live) = query_live_daemon(repo_root) {
        if meta_matches(&live, expected) {
            return Ok(live);
        }
        stop_daemon_inner(repo_root)?;
    } else if daemon_lock_held(repo_root) {
        let existing = poll_until(STARTUP_TIMEOUT, || {
            if let Some(live) = query_live_daemon(repo_root) {
                return Ok(Some(Some(live)));
            }
            Ok((!daemon_lock_held(repo_root)).then_some(None))
        })?;
        match existing {
            Some(Some(live)) if meta_matches(&live, expected) => return Ok(live),
            Some(Some(_)) => {
                stop_daemon_inner(repo_root)?;
            }
            Some(None) => {}
            None => bail!(
                "timed out waiting for weld daemon at {}",
                socket_path(repo_root).display()
            ),
        }
    }
    let mut child = spawn_daemon(repo_root)?;
    poll_until(STARTUP_TIMEOUT, || {
        if let Some(live) = query_live_daemon(repo_root)
            && meta_matches(&live, expected)
        {
            return Ok(Some(live));
        }
        if let Some(status) = child.try_wait()?
            && !status.success()
        {
            bail!("weld daemon exited during startup with status {status}");
        }
        Ok(None)
    })?
    .ok_or_else(|| {
        anyhow!(
            "timed out waiting for weld daemon at {}",
            socket_path(repo_root).display()
        )
    })
}

fn poll_until<T>(
    timeout: Duration,
    mut check: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check()? {
            return Ok(Some(value));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn spawn_daemon(repo_root: &Path) -> Result<Child> {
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
                return Err(IoError::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("spawn weld daemon process")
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
    // Prefer `daemon.lock`'s PID because the lock holder writes it before replacing stale metadata.
    let stored_pid = read_lock_pid(repo_root).or_else(|| meta.as_ref().map(|item| item.pid));
    let sock_path = resolve_socket_path(repo_root, meta.as_ref());
    let mut sent_stop = false;
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        if write_frame(&mut stream, &ClientRequest::Stop).is_ok() {
            let _ = read_frame::<ServerFrame>(&mut stream);
            sent_stop = true;
        }
    }
    if sent_stop && wait_for_daemon_unlock(repo_root, Duration::from_millis(500)) {
        cleanup_stale_files(repo_root);
        return Ok(true);
    }
    if daemon_lock_held(repo_root)
        && let Some(pid) = stored_pid
        && pid > 1
        && pid <= i32::MAX as u32
    {
        unsafe {
            libc::kill(pid as i32, SIGTERM);
        }
        sent_stop = true;
    }
    if !wait_for_daemon_unlock(repo_root, Duration::from_secs(5)) {
        bail!("timed out waiting for weld daemon to stop");
    }
    cleanup_stale_files(repo_root);
    Ok(sent_stop)
}

fn wait_for_daemon_unlock(repo_root: &Path, timeout: Duration) -> bool {
    poll_until(timeout, || Ok((!daemon_lock_held(repo_root)).then_some(())))
        .is_ok_and(|res| res.is_some())
}

#[cfg(test)]
#[path = "../../tests/unit_daemon.rs"]
mod tests;
