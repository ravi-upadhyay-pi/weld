use std::env;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::thread;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::cli::WELD_VERSION;
use crate::daemon::protocol::DaemonMeta;
use crate::fs_util::ensure_private_cache_dir;
use crate::fs_util::sha256_bytes;

const META_NAME: &str = "daemon.meta";
const LOCK_NAME: &str = "daemon.lock";
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;
const LOCK_RETRY_ATTEMPTS: usize = 5;
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(5);

/// Attempts to acquire the non-blocking exclusive daemon lock for `repo_root`.
pub(super) fn try_lock_daemon(repo_root: &Path) -> Result<Option<File>> {
    let path = lock_path(repo_root);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open daemon lock {}", path.display()))?;
    for attempt in 0..LOCK_RETRY_ATTEMPTS {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if attempt + 1 < LOCK_RETRY_ATTEMPTS => {
                thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("lock {}", path.display()));
            }
        }
    }
    Ok(None)
}

/// Records the current daemon PID inside an already-locked `daemon.lock` file.
pub(super) fn write_lock_pid(file: &mut File) {
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = writeln!(file, "{}", process::id());
    let _ = file.flush();
}

/// Reads the recorded daemon PID from `daemon.lock`, if present and valid.
pub(super) fn read_lock_pid(repo_root: &Path) -> Option<u32> {
    fs::read_to_string(lock_path(repo_root))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Computes the private per-repo Unix domain socket path without touching the filesystem.
pub(super) fn socket_path(repo_root: &Path) -> Result<PathBuf> {
    let digest = sha256_bytes(repo_root.as_os_str().as_bytes());
    let file_name = format!("{}.sock", &digest[..16]);
    let sock_path = env::var_os("XDG_RUNTIME_DIR")
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("weld").join(&file_name))
        .filter(|sock| sock.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES)
        .unwrap_or_else(|| {
            PathBuf::from(format!("/tmp/weld-{}", unsafe { libc::geteuid() })).join(&file_name)
        });
    if sock_path.as_os_str().len() > MAX_UNIX_SOCKET_PATH_BYTES {
        bail!(
            "daemon socket path exceeds Unix limit: {}",
            sock_path.display()
        );
    }
    Ok(sock_path)
}

/// Computes the per-repo socket path and ensures its private parent directory exists.
pub(super) fn prepare_socket_path(repo_root: &Path) -> Result<PathBuf> {
    let sock_path = socket_path(repo_root)?;
    let parent = sock_path.parent().expect("socket path has parent dir");
    ensure_private_cache_dir(parent)?;
    Ok(sock_path)
}

/// Returns the metadata file path under `repo_root/weld-out`.
pub(super) fn meta_path(repo_root: &Path) -> PathBuf {
    out_path(repo_root, META_NAME)
}

/// Returns the daemon lock file path under `repo_root/weld-out`.
pub(super) fn lock_path(repo_root: &Path) -> PathBuf {
    out_path(repo_root, LOCK_NAME)
}

/// Captures executable identity and environment fingerprint metadata for the current process.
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

/// Returns true when the daemon lock file exists and is held by another process.
pub(super) fn daemon_lock_held(repo_root: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(lock_path(repo_root)) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// Removes stale daemon metadata and socket files for `repo_root`.
pub(super) fn cleanup_stale_files(repo_root: &Path) {
    let meta_file = meta_path(repo_root);
    if let Some(meta) = read_meta(&meta_file) {
        let _ = fs::remove_file(&meta.socket_path);
    }
    if let Ok(path) = socket_path(repo_root) {
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_file(meta_file);
}

/// Returns true when `live` matches the expected binary identity, version, and env fingerprint.
pub(super) fn meta_matches(live: &DaemonMeta, expected: &DaemonMeta) -> bool {
    live.exe_path == expected.exe_path
        && live.exe_mtime_secs == expected.exe_mtime_secs
        && live.exe_mtime_nanos == expected.exe_mtime_nanos
        && live.exe_size == expected.exe_size
        && live.version == expected.version
        && live.env_fingerprint == expected.env_fingerprint
}

/// Reads and parses `daemon.meta` if present and valid JSON.
pub(super) fn read_meta(path: &Path) -> Option<DaemonMeta> {
    let raw = fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn out_path(repo_root: &Path, name: &str) -> PathBuf {
    repo_root.join("weld-out").join(name)
}

fn compute_env_fingerprint() -> String {
    let keys = [
        "WELD_CACHE_DIR",
        "WELD_CONFIG",
        "WELD_DOWNLOAD_CACHE",
        "WELD_WATCHER",
        "HOME",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "WELD_INSTALL_DIR",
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
