use std::fs;
use std::fs::File;
use std::fs::Metadata;
#[cfg(unix)]
use std::fs::Permissions;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::RwLock;
use parking_lot::RwLockReadGuard;
use parking_lot::RwLockWriteGuard;
use sha2::Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;
#[cfg(not(windows))]
use tempfile::PathPersistError;

static EXEC_FILE_LOCK: RwLock<()> = RwLock::new(());

/// Guards `Command::spawn` so forks never inherit an open writable executable file descriptor.
pub fn lock_exec_spawn() -> RwLockReadGuard<'static, ()> {
    EXEC_FILE_LOCK.read()
}

/// Guards executable file creation until the writable file descriptor is closed.
pub fn lock_exec_write() -> RwLockWriteGuard<'static, ()> {
    EXEC_FILE_LOCK.write()
}

pub const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const SHORT_HASH_HEX_LEN: usize = 8;
const HEX_DIGITS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];
static LINK_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Computes the lowercase hex SHA-256 digest of an in-memory byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

/// Streams a file in fixed chunks and returns `(sha256_hex, size_bytes)`.
pub fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let size = stream_file(path, |chunk| hasher.update(chunk))?;
    Ok((hex_encode(&hasher.finalize()), size))
}

/// Encodes raw bytes as lowercase hexadecimal text.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX_DIGITS[(byte >> 4) as usize]);
        encoded.push(HEX_DIGITS[(byte & 0x0f) as usize]);
    }
    encoded
}

/// Returns the first 8 lowercase hex characters of `text`'s SHA-256 digest.
pub fn short_hash(text: &str) -> String {
    sha256_bytes(text.as_bytes())[..SHORT_HASH_HEX_LEN].to_string()
}

/// Removes a file, symlink, or directory tree if present; ignores `NotFound`.
/// Never chmods regular files on Unix so shared CAS hardlink inodes stay immutable.
pub fn remove_if_exists(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if meta.is_dir() {
        make_tree_writable(path);
        return ignore_not_found(fs::remove_dir_all(path), "remove dir", path);
    }
    make_non_dir_writable(path, &meta);
    remove_non_dir(path, &meta)
}

/// Validates that `rel` stays under `root` and contains no symlink components.
pub fn check_no_symlinks(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        bail!("invalid relative path '{rel}'");
    }
    let mut current = root.to_path_buf();
    let mut walked = false;
    for component in Path::new(rel).components() {
        let Component::Normal(segment) = component else {
            bail!("unsafe path component in '{rel}'");
        };
        current.push(segment);
        walked = true;
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!("symlink component rejected at '{}'", current.display());
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("stat {}", current.display())),
        }
    }
    if !walked {
        bail!("relative path '{rel}' resolves to empty path");
    }
    Ok(current)
}

/// Writes `bytes` atomically via a temp file in `dest`'s parent directory.
pub fn atomic_write_bytes(dest: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    atomic_write_from(dest, executable, |tmp| {
        tmp.write_all(bytes)
            .with_context(|| format!("write temp for {}", dest.display()))
    })
}

/// Hardlinks `src` to `dest` on the same filesystem, falling back to an atomic copy.
/// Rejects symlink sources and never alters `src`'s permission bits.
pub fn link_or_copy_file(src: &Path, dest: &Path, executable: bool) -> Result<()> {
    let src_meta =
        fs::symlink_metadata(src).with_context(|| format!("stat source {}", src.display()))?;
    if !src_meta.is_file() {
        bail!("source is not a regular file: {}", src.display());
    }
    if is_same_path(src, dest)
        || fs::symlink_metadata(dest)
            .is_ok_and(|dest_meta| is_same_inode_and_mode(&src_meta, &dest_meta, executable))
    {
        return Ok(());
    }
    let parent = require_parent(dest)?;
    fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    // Skip hardlinking if modes differ so we never mutate an immutable source inode.
    if is_executable(&src_meta) == executable && try_hard_link_atomic(src, dest, parent)? {
        return Ok(());
    }
    atomic_write_from(dest, executable, |tmp| {
        let mut reader = File::open(src).with_context(|| format!("open {}", src.display()))?;
        io::copy(&mut reader, tmp)
            .with_context(|| format!("copy {} to {}", src.display(), dest.display()))?;
        Ok(())
    })
}

/// Recursively copies a directory tree, preserving file executable bits and rejecting symlinks.
pub fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
    let src_meta = fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
    if !src_meta.is_dir() {
        bail!("source is not a directory: {}", src.display());
    }
    if let Ok(dest_meta) = fs::symlink_metadata(dest) {
        if dest_meta.file_type().is_symlink() {
            bail!("symlink destination rejected: {}", dest.display());
        }
        if !dest_meta.is_dir() {
            bail!(
                "destination exists and is not a directory: {}",
                dest.display()
            );
        }
    }
    fs::create_dir_all(dest).with_context(|| format!("create dir {}", dest.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read dir {}", src.display()))? {
        let entry = entry?;
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path)
            .with_context(|| format!("stat {}", entry_path.display()))?;
        let target_path = dest.join(entry.file_name());
        if meta.file_type().is_symlink() {
            bail!(
                "symlink rejected during directory copy: {}",
                entry_path.display()
            );
        }
        if meta.is_dir() {
            copy_dir_recursive(&entry_path, &target_path)?;
            continue;
        }
        if meta.is_file() {
            link_or_copy_file(&entry_path, &target_path, is_executable(&meta))?;
            continue;
        }
        bail!(
            "unsupported file type during directory copy: {}",
            entry_path.display()
        );
    }
    Ok(())
}

/// Returns whether file metadata represents an executable file on this platform.
#[cfg(unix)]
pub fn is_executable(meta: &Metadata) -> bool {
    (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
pub fn is_executable(_meta: &Metadata) -> bool {
    false
}

/// Marks `path` read-only, preserving executable permission when requested.
#[cfg(unix)]
pub fn set_readonly_mode(path: &Path, executable: bool) -> Result<()> {
    let mode = if executable { 0o555 } else { 0o444 };
    fs::set_permissions(path, Permissions::from_mode(mode))
        .with_context(|| format!("chmod readonly {}", path.display()))
}

#[cfg(not(unix))]
pub fn set_readonly_mode(path: &Path, _executable: bool) -> Result<()> {
    let mut permissions = fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("set readonly {}", path.display()))
}

/// Sets writable file mode bits (`0o755` when executable, else `0o644`) on Unix.
#[cfg(unix)]
pub fn set_file_mode(path: &Path, executable: bool) -> Result<()> {
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", path.display()))
}

#[cfg(not(unix))]
pub fn set_file_mode(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

/// Creates a symlink at `dest` pointing to `target`.
#[cfg(unix)]
pub fn create_symlink(target: impl AsRef<Path>, dest: &Path) -> Result<()> {
    let target = target.as_ref();
    symlink(target, dest)
        .with_context(|| format!("symlink {} -> {}", dest.display(), target.display()))
}

#[cfg(not(unix))]
pub fn create_symlink(_target: impl AsRef<Path>, dest: &Path) -> Result<()> {
    bail!(
        "symlinks are unsupported on this platform: {}",
        dest.display()
    )
}

pub(crate) fn atomic_write_from(
    dest: &Path,
    executable: bool,
    write_fn: impl FnOnce(&mut NamedTempFile) -> Result<()>,
) -> Result<()> {
    let parent = require_parent(dest)?;
    fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    let _exec_guard = executable.then(lock_exec_write);
    let mut tmp = NamedTempFile::new_in(parent)?;
    write_fn(&mut tmp)?;
    set_open_file_mode(tmp.as_file(), executable)?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("sync temp for {}", dest.display()))?;
    remove_if_dest_dir(dest)?;
    persist_atomic(tmp, dest)
}

fn try_hard_link_atomic(src: &Path, dest: &Path, parent: &Path) -> Result<bool> {
    let tmp_path = loop {
        let seq = LINK_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".weld-link-{}-{seq}", process::id()));
        match fs::hard_link(src, &candidate) {
            Ok(()) => break candidate,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return Ok(false),
        }
    };
    let result = remove_if_dest_dir(dest).and_then(|()| rename_over_dest(&tmp_path, dest));
    let _ = fs::remove_file(&tmp_path);
    result.map(|()| true)
}

fn remove_if_dest_dir(dest: &Path) -> Result<()> {
    if fs::symlink_metadata(dest).is_ok_and(|meta| meta.is_dir()) {
        remove_if_exists(dest)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn persist_atomic(tmp: NamedTempFile, dest: &Path) -> Result<()> {
    // Close the writable descriptor before renaming so concurrent execve cannot observe ETXTBSY.
    tmp.into_temp_path()
        .persist(dest)
        .map_err(|err: PathPersistError| anyhow!("persist {}: {}", dest.display(), err.error))?;
    Ok(())
}

#[cfg(windows)]
fn persist_atomic(tmp: NamedTempFile, dest: &Path) -> Result<()> {
    match tmp.persist(dest) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == ErrorKind::PermissionDenied => {
            clear_readonly_if_file(dest);
            err.file
                .persist(dest)
                .map_err(|retry| anyhow!("persist {}: {}", dest.display(), retry.error))?;
            Ok(())
        }
        Err(err) => Err(anyhow!("persist {}: {}", dest.display(), err.error)),
    }
}

#[cfg(not(windows))]
fn rename_over_dest(tmp_path: &Path, dest: &Path) -> Result<()> {
    fs::rename(tmp_path, dest)
        .with_context(|| format!("rename {} to {}", tmp_path.display(), dest.display()))
}

#[cfg(windows)]
fn rename_over_dest(tmp_path: &Path, dest: &Path) -> Result<()> {
    match fs::rename(tmp_path, dest) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            clear_readonly_if_file(dest);
            fs::rename(tmp_path, dest)
                .with_context(|| format!("rename {} to {}", tmp_path.display(), dest.display()))
        }
        Err(err) => {
            Err(err).with_context(|| format!("rename {} to {}", tmp_path.display(), dest.display()))
        }
    }
}

#[cfg(unix)]
pub(crate) fn is_same_inode_and_mode(
    src_meta: &Metadata,
    dest_meta: &Metadata,
    executable: bool,
) -> bool {
    dest_meta.is_file()
        && dest_meta.dev() == src_meta.dev()
        && dest_meta.ino() == src_meta.ino()
        && is_executable(dest_meta) == executable
}

#[cfg(not(unix))]
pub(crate) fn is_same_inode_and_mode(
    _src_meta: &Metadata,
    _dest_meta: &Metadata,
    _executable: bool,
) -> bool {
    false
}

fn is_same_path(src: &Path, dest: &Path) -> bool {
    if src == dest {
        return true;
    }
    let (Some(src_name), Some(dest_name)) = (src.file_name(), dest.file_name()) else {
        return false;
    };
    if src_name != dest_name {
        return false;
    }
    let (Ok(src_parent), Ok(dest_parent)) = (require_parent(src), require_parent(dest)) else {
        return false;
    };
    match (fs::canonicalize(src_parent), fs::canonicalize(dest_parent)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn stream_file(path: &Path, mut on_chunk: impl FnMut(&[u8])) -> Result<u64> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buffer = [0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let count = file
            .read(&mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if count == 0 {
            return Ok(total);
        }
        on_chunk(&buffer[..count]);
        total += count as u64;
    }
}

fn require_parent(path: &Path) -> Result<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(anyhow!("path has no parent directory: {}", path.display())),
    }
}

fn ignore_not_found(result: io::Result<()>, action: &str, path: &Path) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("{action} {}", path.display())),
    }
}

#[cfg(unix)]
fn set_open_file_mode(file: &File, executable: bool) -> Result<()> {
    let mode = if executable { 0o755 } else { 0o644 };
    file.set_permissions(Permissions::from_mode(mode))
        .context("fchmod temp file")
}

#[cfg(not(unix))]
fn set_open_file_mode(_file: &File, _executable: bool) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn remove_non_dir(path: &Path, _meta: &Metadata) -> Result<()> {
    ignore_not_found(fs::remove_file(path), "remove file", path)
}

#[cfg(windows)]
fn remove_non_dir(path: &Path, meta: &Metadata) -> Result<()> {
    if meta.file_type().is_symlink_dir() {
        return ignore_not_found(fs::remove_dir(path), "remove symlink dir", path);
    }
    ignore_not_found(fs::remove_file(path), "remove file", path)
}

#[cfg(unix)]
fn make_non_dir_writable(_path: &Path, _meta: &Metadata) {}

#[cfg(not(unix))]
fn make_non_dir_writable(path: &Path, meta: &Metadata) {
    if !meta.file_type().is_symlink() {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

#[cfg(windows)]
fn clear_readonly_if_file(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.is_dir()
    {
        make_non_dir_writable(path, &meta);
    }
}

#[cfg(unix)]
fn make_dir_writable(dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.is_dir()
    {
        let _ = fs::set_permissions(
            dir,
            Permissions::from_mode(meta.permissions().mode() | 0o700),
        );
    }
}

#[cfg(not(unix))]
fn make_dir_writable(dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.is_dir()
    {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(dir, permissions);
    }
}

fn make_tree_writable(dir: &Path) {
    make_dir_writable(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() {
                make_tree_writable(&path);
            } else {
                make_non_dir_writable(&path, &meta);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit_fs_util.rs"]
mod tests;
