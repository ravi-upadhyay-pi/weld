use std::env;
use std::fs;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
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
use crate::daemon::paths::compute_socket_path;
use crate::daemon::paths::current_exe_meta;
use crate::daemon::paths::daemon_lock_held;
use crate::daemon::paths::lock_path;
use crate::daemon::paths::meta_matches;
use crate::daemon::paths::meta_path;
use crate::daemon::paths::read_meta;
use crate::daemon::protocol::ClientRequest;
use crate::daemon::protocol::CommandResponse;
use crate::daemon::protocol::DaemonMeta;
use crate::daemon::protocol::ServerFrame;
use crate::daemon::protocol::read_frame;
use crate::daemon::protocol::write_frame;
use crate::daemon::server::serve_daemon;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const WATCH_POLL_TIMEOUT_MS: i32 = 200;
const WATCH_RETRY_BACKOFF_MS: i32 = 200;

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
    if !meta_path(repo_root).exists() && !lock_path(repo_root).exists() {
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
        ServerFrame::Finished(resp) if resp.ok => Ok(resp.output_json.as_deref() == Some("true")),
        ServerFrame::Finished(resp) => bail!(
            "{}",
            resp.error
                .unwrap_or_else(|| "daemon flush failed".to_string())
        ),
        ServerFrame::Event(_) => Ok(true),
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
        let sock_path = read_meta(&meta_path(&canonical))
            .filter(|meta| meta_matches(meta, &expected))
            .map(|meta| PathBuf::from(meta.socket_path));
        let wait_result = match sock_path {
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
            Ok(ServerFrame::Event(_)) => {}
            Ok(ServerFrame::Finished(resp)) if resp.ok => {
                if resp.output_json.as_deref() == Some("shutdown") {
                    return Ok(None);
                }
                return Ok(Some(DaemonWaitResult::Changed));
            }
            Ok(ServerFrame::Finished(resp)) => {
                return Err(anyhow!(
                    "{}",
                    resp.error
                        .unwrap_or_else(|| "daemon watch failed".to_string())
                ));
            }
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

fn is_retryable_daemon_error(err: &Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<IoError>().is_some_and(|io_err| {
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
                return Err(IoError::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("spawn weld daemon process")?;
    Ok(())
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
