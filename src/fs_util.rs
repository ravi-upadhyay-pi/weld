use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fs;
#[cfg(unix)]
use std::fs::DirBuilder;
use std::fs::File;
use std::fs::Metadata;
#[cfg(unix)]
use std::fs::Permissions;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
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
use std::time::SystemTime;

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
const MAX_SYMLINK_HOPS: usize = 40;
const SHORT_HASH_HEX_LEN: usize = 8;
const HEX_DIGITS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];
static LINK_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Lightweight filesystem stamp used to validate cached manifests, ignore files, and outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    len: u64,
    mtime: Option<SystemTime>,
}

impl FileStamp {
    /// Captures metadata for `path`, returning `None` if missing or inaccessible.
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self::from_meta(&meta))
    }

    /// Captures metadata from an already-fetched `fs::Metadata`.
    pub fn from_meta(meta: &Metadata) -> Self {
        Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime_sec: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
            len: meta.len(),
            mtime: meta.modified().ok(),
        }
    }
}

/// Ensures `dir` exists as a real directory owned by the current user with `0o700` permissions on Unix.
#[cfg(unix)]
pub fn ensure_private_cache_dir(dir: &Path) -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    match fs::symlink_metadata(dir) {
        Ok(meta) => verify_private_cache_dir(dir, &meta, uid),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(dir)
                .with_context(|| format!("create temp cache dir {}", dir.display()))?;
            let meta = fs::symlink_metadata(dir)
                .with_context(|| format!("stat temp cache dir {}", dir.display()))?;
            verify_private_cache_dir(dir, &meta, uid)
        }
        Err(err) => Err(err).with_context(|| format!("stat temp cache dir {}", dir.display())),
    }
}

#[cfg(unix)]
fn verify_private_cache_dir(dir: &Path, meta: &Metadata, uid: u32) -> Result<()> {
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("temp cache dir {} is not a real directory", dir.display());
    }
    if meta.uid() != uid {
        bail!(
            "temp cache dir {} is owned by uid {}, expected {uid}",
            dir.display(),
            meta.uid()
        );
    }
    if (meta.permissions().mode() & 0o077) != 0 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", dir.display()))?;
    }
    Ok(())
}

/// Ensures `dir` exists on non-Unix platforms.
#[cfg(not(unix))]
pub fn ensure_private_cache_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create temp cache dir {}", dir.display()))
}

/// Returns true when `raw` names a single absolute host path rather than a `//` label or `:` search path list.
pub fn is_abs_host_path(raw: &str) -> bool {
    if raw.starts_with('/') && !raw.starts_with("//") {
        return !raw.contains(':');
    }
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && !raw[2..].contains(':')
}

/// Computes a normalized relative path from `base` to `target`.
pub fn relative_path_from(target: &str, base: &str) -> String {
    let target_parts = normalized_components(target);
    let base_parts = normalized_components(base);
    let common = target_parts
        .iter()
        .zip(base_parts.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut out = vec![".."; base_parts.len() - common];
    for segment in &target_parts[common..] {
        out.push(*segment);
    }
    if out.is_empty() {
        return ".".to_string();
    }
    out.join("/")
}

fn normalized_components(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(segment) => {
                if let Some(text) = segment.to_str() {
                    parts.push(text);
                }
            }
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts
}

/// Returns true when `path` matches segment-aware glob `pattern` supporting `*`, `**`, `?`, and dir prefixes.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let is_dir_prefix = pattern.ends_with('/');
    let mut pat_segs: Vec<&str> = pattern
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    if is_dir_prefix {
        if pat_segs.is_empty() {
            return true;
        }
        pat_segs.push("**");
    }
    let path_segs: Vec<Vec<char>> = path
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .map(|seg| seg.chars().collect())
        .collect();
    let mut dp = vec![false; path_segs.len() + 1];
    dp[0] = true;
    for pat_seg in &pat_segs {
        let mut next = vec![false; path_segs.len() + 1];
        if *pat_seg == "**" {
            next[0] = dp[0];
            for j in 1..=path_segs.len() {
                next[j] = dp[j] || next[j - 1];
            }
        } else {
            let pat_chars: Vec<char> = pat_seg.chars().collect();
            for j in 1..=path_segs.len() {
                next[j] = dp[j - 1] && match_segment(&pat_chars, &path_segs[j - 1]);
            }
        }
        dp = next;
    }
    dp[path_segs.len()]
}

fn match_segment(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == text[ti] || pat[pi] == '?') {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < pat.len() && pat[pi] == '*' {
            pi += 1;
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(saved_pi) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = saved_pi;
            continue;
        }
        return false;
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Checks whether `path` already exists as a regular file with matching SHA-256 and executable bit.
pub fn file_matches(path: &Path, expected_sha256: &str, expected_exec: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || is_executable(&meta) != expected_exec {
        return false;
    }
    sha256_file(path).is_ok_and(|(actual, _)| actual == expected_sha256)
}

/// Ensures a symlink inside an immutable tree stays relative and cannot escape the tree root.
pub fn validate_tree_symlink(entry_rel: &str, target: &str) -> Result<()> {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains('\0')
    {
        bail!("unsafe symlink target '{target}' at '{entry_rel}'");
    }
    let mut depth: isize = entry_rel
        .rsplit_once('/')
        .map_or(0, |(parent, _)| parent.split('/').count() as isize);
    for component in Path::new(target).components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    bail!("symlink target '{target}' at '{entry_rel}' escapes directory root");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("absolute symlink target '{target}' rejected at '{entry_rel}'");
            }
        }
    }
    Ok(())
}

/// Validates chained symlink paths from `(entry_rel, target)` pairs without constructing `TreeEntry`s.
pub fn validate_symlink_map(symlinks: &BTreeMap<String, String>) -> Result<()> {
    for (entry_rel, target) in symlinks {
        let mut current: Vec<String> = entry_rel
            .rsplit_once('/')
            .map_or(Vec::new(), |(parent, _)| {
                parent.split('/').map(ToString::to_string).collect()
            });
        let mut remaining: VecDeque<String> = target.split('/').map(ToString::to_string).collect();
        let mut hops = 0usize;
        while let Some(segment) = remaining.pop_front() {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                if current.pop().is_none() {
                    bail!("chained symlink '{entry_rel}' -> '{target}' escapes directory root");
                }
                continue;
            }
            current.push(segment);
            let candidate = current.join("/");
            if let Some(next_target) = symlinks.get(&candidate) {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    bail!("symlink cycle or excessive chain depth at '{entry_rel}'");
                }
                validate_tree_symlink(&candidate, next_target)?;
                current.pop();
                for part in next_target.split('/').rev() {
                    remaining.push_front(part.to_string());
                }
            }
        }
    }
    Ok(())
}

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
