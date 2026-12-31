use std::env;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::process::Command as ProcessCommand;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::bail;
use libc::SIGTERM;
use serde_json::json;

use crate::cli::DaemonCommand;
use crate::cli::WELD_VERSION;
use crate::cli::progress::ProgressReporter;
use crate::daemon::protocol::ClientRequest;
use crate::daemon::protocol::CommandResponse;
use crate::daemon::protocol::DaemonMeta;
use crate::daemon::protocol::ServerFrame;
use crate::daemon::protocol::read_frame;
use crate::daemon::protocol::write_frame;
use crate::daemon::server::serve_daemon;
use crate::fs_util::ensure_private_cache_dir;
use crate::fs_util::sha256_bytes;

const META_NAME: &str = "daemon.meta";
const LOCK_NAME: &str = "daemon.lock";
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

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
        ServerFrame::Finished(resp) if resp.ok => Ok(resp.output_json.as_deref() == Some("true")),
        ServerFrame::Finished(resp) => bail!(
            "{}",
            resp.error
                .unwrap_or_else(|| "daemon flush failed".to_string())
        ),
        ServerFrame::Event(_) => Ok(true),
    }
}

pub(super) fn try_lock_daemon(repo_root: &Path) -> Result<Option<File>> {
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

pub(super) fn compute_socket_path(repo_root: &Path) -> Result<PathBuf> {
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

pub(super) fn meta_path(repo_root: &Path) -> PathBuf {
    repo_root.join("weld-out").join(META_NAME)
}

pub(super) fn current_exe_meta(sock_path: &Path) -> Result<DaemonMeta> {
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

fn lock_path(repo_root: &Path) -> PathBuf {
    repo_root.join("weld-out").join(LOCK_NAME)
}

fn meta_matches(live: &DaemonMeta, expected: &DaemonMeta) -> bool {
    live.exe_path == expected.exe_path
        && live.exe_mtime_secs == expected.exe_mtime_secs
        && live.exe_mtime_nanos == expected.exe_mtime_nanos
        && live.exe_size == expected.exe_size
        && live.version == expected.version
        && live.env_fingerprint == expected.env_fingerprint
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

fn read_meta(path: &Path) -> Option<DaemonMeta> {
    let raw = fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}
