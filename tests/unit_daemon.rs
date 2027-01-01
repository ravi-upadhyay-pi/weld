use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::process::Stdio;
use std::thread;

use tempfile::tempdir;

use super::RunAttemptError;
use super::stop_daemon_inner;
use super::try_run_once;
use crate::cli::progress::ProgressReporter;
use crate::cli::progress::UiEvent;
use crate::daemon::paths::lock_path;
use crate::daemon::paths::meta_path;
use crate::daemon::protocol::ClientRequest;
use crate::daemon::protocol::DaemonMeta;
use crate::daemon::protocol::ServerFrame;
use crate::daemon::protocol::read_frame;
use crate::daemon::protocol::write_frame;

fn dummy_request() -> ClientRequest {
    ClientRequest::Run {
        cli_args: vec!["weld".to_string(), "build".to_string()],
        cwd: "/tmp".to_string(),
        stream_events: true,
    }
}

#[test]
fn try_run_once_disconnect_before_first_frame_is_retryable() {
    // Arrange: Unix socket server that reads the request and closes immediately.
    let dir = tempdir().unwrap();
    let sock_path = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _: ClientRequest = read_frame(&mut stream).unwrap();
    });

    // Act: issue a daemon command request against the closing server.
    let result = try_run_once(&sock_path, &dummy_request(), &ProgressReporter::disabled());
    server.join().unwrap();

    // Assert: pre-execution disconnect is classified as retryable.
    assert!(matches!(result, Err(RunAttemptError::Retryable(_))));
}

#[test]
fn try_run_once_disconnect_after_event_frame_is_fatal() {
    // Arrange: Unix socket server that emits one event frame and then closes without finishing.
    let dir = tempdir().unwrap();
    let sock_path = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _: ClientRequest = read_frame(&mut stream).unwrap();
        write_frame(
            &mut stream,
            &ServerFrame::Event(UiEvent::WorkAdded { count: 1 }),
        )
        .unwrap();
    });

    // Act: issue a daemon command request against the mid-execution crashing server.
    let result = try_run_once(&sock_path, &dummy_request(), &ProgressReporter::disabled());
    server.join().unwrap();

    // Assert: mid-execution disconnect is fatal so the client never re-executes the command.
    assert!(matches!(result, Err(RunAttemptError::Fatal(_))));
}

#[test]
fn stop_daemon_inner_prefers_lock_pid_over_stale_meta_pid() {
    // Arrange: lock-holder child owning `daemon.lock` and a separate decoy child listed in `daemon.meta`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::create_dir_all(repo.join("weld-out")).unwrap();
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path(&repo))
        .unwrap();
    lock_file.try_lock().unwrap();
    let mut holder = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::from(lock_file))
        .spawn()
        .unwrap();
    let mut pid_file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(lock_path(&repo))
        .unwrap();
    writeln!(pid_file, "{}", holder.id()).unwrap();
    pid_file.flush().unwrap();
    let mut decoy = Command::new("sleep").arg("30").spawn().unwrap();
    let meta = DaemonMeta {
        pid: decoy.id(),
        exe_path: "/nonexistent/weld".to_string(),
        exe_mtime_secs: 0,
        exe_mtime_nanos: 0,
        exe_size: 0,
        version: "0.0.0".to_string(),
        socket_path: repo
            .join("weld-out/missing.sock")
            .to_string_lossy()
            .to_string(),
        env_fingerprint: String::new(),
    };
    fs::write(meta_path(&repo), serde_json::to_vec(&meta).unwrap()).unwrap();

    // Act: stop the daemon using the lock file and stale metadata.
    let stopped = stop_daemon_inner(&repo);
    let decoy_still_alive = decoy.try_wait().unwrap().is_none();
    let _ = holder.kill();
    let _ = holder.wait();
    let _ = decoy.kill();
    let _ = decoy.wait();

    // Assert: `stop_daemon_inner` stops the lock holder and leaves the decoy PID untouched.
    assert!(stopped.unwrap());
    assert!(decoy_still_alive);
}
