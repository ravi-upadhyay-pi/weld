use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::env;
#[cfg(windows)]
use std::ffi::OsStr;
use std::ffi::OsString;
#[cfg(windows)]
use std::ffi::c_void;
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
#[cfg(windows)]
use std::iter;
#[cfg(windows)]
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::symlink_dir;
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process;
#[cfg(windows)]
use std::ptr;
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

/// Returns true when `raw` matches a truthy flag value (`1`, `true`, `yes`, or `on`).
pub fn is_env_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Returns true when environment variable `name` is set to a truthy flag value.
pub fn env_truthy(name: &str) -> bool {
    env::var(name).is_ok_and(|val| is_env_truthy(&val))
}

/// Returns the value of environment variable `name` when it is set and non-empty.
pub fn non_empty_env_os(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

/// Resolves the platform user cache base directory (`$XDG_CACHE_HOME/weld`, `$HOME/.cache/weld`,
/// `%LOCALAPPDATA%\weld`, or `%USERPROFILE%\.cache\weld`).
pub fn user_cache_base_dir() -> Option<PathBuf> {
    user_base_dir("XDG_CACHE_HOME", &[".cache"])
}

/// Resolves the platform user data base directory (`$XDG_DATA_HOME/weld`, `$HOME/.local/share/weld`,
/// `%LOCALAPPDATA%\weld`, or `%USERPROFILE%\.local\share\weld`).
pub(crate) fn user_data_base_dir() -> Option<PathBuf> {
    user_base_dir("XDG_DATA_HOME", &[".local", "share"])
}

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

/// Ensures `dir` exists on non-Unix platforms.
#[cfg(not(unix))]
pub fn ensure_private_cache_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create temp cache dir {}", dir.display()))
}

/// Canonicalizes `path`, stripping Windows verbatim (`\\?\`) prefixes when representable.
pub fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        return Ok(strip_windows_verbatim(canonical));
    }
    #[cfg(not(windows))]
    Ok(canonical)
}

/// Returns true when metadata identifies a symlink or Windows reparse point (including NTFS junctions).
#[cfg(windows)]
pub fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
pub fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Links directory `dest` to immutable directory `target` without recursing into `target`.
#[cfg(unix)]
pub fn stage_dir_link(target: &Path, dest: &Path) -> Result<()> {
    create_symlink(target, dest)
}

/// Creates an NTFS directory junction at `dest` pointing to `target`, falling back to a hardlinked copy.
#[cfg(windows)]
pub fn stage_dir_link(target: &Path, dest: &Path) -> Result<()> {
    if create_ntfs_junction(target, dest).is_ok() {
        return Ok(());
    }
    copy_dir_hardlinked(target, dest)
}

/// Returns true when `raw` names a single absolute host path rather than a `//` label or search path list.
pub fn is_abs_host_path(raw: &str) -> bool {
    if cfg!(windows) && raw.contains(';') {
        return false;
    }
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

/// Returns true when `path` matches segment-aware glob `pattern` supporting `*`, `**`, `?`, and dir prefixes.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let is_dir_prefix = pattern.ends_with('/');
    let trimmed_pat = pattern.trim_matches('/');
    if is_dir_prefix && trimmed_pat.is_empty() {
        return true;
    }
    let mut pat_iter = trimmed_pat
        .split('/')
        .filter(is_non_empty_seg as fn(&&str) -> bool)
        .chain(is_dir_prefix.then_some("**"));
    let mut path_iter = path
        .trim_matches('/')
        .split('/')
        .filter(is_non_empty_seg as fn(&&str) -> bool);
    let mut next_pat = pat_iter.next();
    let mut next_path = path_iter.next();
    let mut star = None;
    while let Some(path_seg) = next_path {
        if let Some(pat_seg) = next_pat {
            if pat_seg == "**" {
                next_pat = pat_iter.next();
                star = Some((pat_iter.clone(), next_pat, path_iter.clone()));
                continue;
            }
            if match_segment(pat_seg, path_seg) {
                next_pat = pat_iter.next();
                next_path = path_iter.next();
                continue;
            }
        }
        let Some((saved_pat_iter, saved_next_pat, mut saved_path_iter)) = star.take() else {
            return false;
        };
        next_path = saved_path_iter.next();
        pat_iter = saved_pat_iter.clone();
        next_pat = saved_next_pat;
        path_iter = saved_path_iter.clone();
        star = Some((saved_pat_iter, saved_next_pat, saved_path_iter));
    }
    while next_pat == Some("**") {
        next_pat = pat_iter.next();
    }
    next_pat.is_none()
}

/// Checks whether `path` already exists as a regular file with matching SHA-256 and executable bit.
pub fn file_matches(path: &Path, expected_sha256: &str, expected_exec: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    if is_executable(&meta) != expected_exec {
        return false;
    }
    #[cfg(not(unix))]
    let _ = expected_exec;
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
        validate_tree_symlink(entry_rel, target)?;
        let mut current: Vec<&str> = entry_rel
            .rsplit_once('/')
            .map_or(Vec::new(), |(parent, _)| parent.split('/').collect());
        let mut remaining: VecDeque<&str> = target.split('/').collect();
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
                    remaining.push_front(part);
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

/// Removes a file, symlink, reparse point, or directory tree if present; ignores `NotFound`.
/// Never chmods regular files on Unix or traverses symlinks/junctions so shared CAS stays immutable.
pub fn remove_if_exists(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if is_symlink_or_reparse(&meta) {
        return remove_reparse_or_symlink(path, &meta);
    }
    if meta.is_dir() {
        make_tree_writable(path);
        return ignore_not_found(fs::remove_dir_all(path), "remove dir", path);
    }
    make_non_dir_writable(path, &meta);
    remove_non_dir(path)
}

/// Validates that `rel` stays under `root` and contains no symlink or reparse-point components.
pub fn check_no_symlinks(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        bail!("invalid relative path '{rel}'");
    }
    let mut current = root.to_path_buf();
    for component in Path::new(rel).components() {
        let Component::Normal(segment) = component else {
            bail!("unsafe path component in '{rel}'");
        };
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(meta) if is_symlink_or_reparse(&meta) => {
                bail!("symlink component rejected at '{}'", current.display());
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("stat {}", current.display())),
        }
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
    // Skip hardlinking if modes differ so we never mutate an immutable source inode.
    #[cfg(unix)]
    let mode_matches = is_executable(&src_meta) == executable;
    #[cfg(not(unix))]
    let mode_matches = true;
    if src == dest && mode_matches {
        return Ok(());
    }
    // On macOS, hardlinking a Mach-O executable from CAS lets `dyld` resolve `F_GETPATH`
    // back to the CAS blob path, breaking `@loader_path` `@rpath` lookups.
    let allow_hardlink = mode_matches && (!cfg!(target_os = "macos") || !executable);
    if let Ok(dest_meta) = fs::symlink_metadata(dest) {
        #[cfg(unix)]
        let already_linked =
            allow_hardlink && is_same_inode_and_mode(&src_meta, &dest_meta, executable);
        #[cfg(not(unix))]
        let already_linked = mode_matches
            && (is_same_windows_file(src, dest, &dest_meta) || is_same_path(src, dest));
        if already_linked {
            return Ok(());
        }
    }
    let parent = require_parent(dest)?;
    fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    if allow_hardlink && try_hard_link_atomic(src, dest, parent)? {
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
        if is_symlink_or_reparse(&dest_meta) {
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
        if is_symlink_or_reparse(&meta) {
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

/// Creates a symlink at `dest` pointing to `target`, falling back to file link/copy on privilege errors.
#[cfg(windows)]
pub fn create_symlink(target: impl AsRef<Path>, dest: &Path) -> Result<()> {
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    let target_text = target.as_ref().to_string_lossy().replace('/', "\\");
    let target_path = PathBuf::from(&target_text);
    let resolved = if target_path.is_absolute() {
        target_path.clone()
    } else {
        require_parent(dest)?.join(&target_path)
    };
    let is_dir = fs::metadata(&resolved).is_ok_and(|meta| meta.is_dir());
    let result = if is_dir {
        symlink_dir(&target_path, dest)
    } else {
        symlink_file(&target_path, dest)
    };
    match result {
        Ok(()) => Ok(()),
        Err(err)
            if err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
                && !target_path.is_absolute() =>
        {
            if is_dir {
                return create_ntfs_junction(&resolved, dest);
            }
            if fs::symlink_metadata(&resolved).is_ok_and(|meta| meta.is_file()) {
                return link_or_copy_file(&resolved, dest, false);
            }
            Err(err)
                .with_context(|| format!("symlink {} -> {}", dest.display(), target_path.display()))
        }
        Err(err) => Err(err)
            .with_context(|| format!("symlink {} -> {}", dest.display(), target_path.display())),
    }
}

#[cfg(not(any(unix, windows)))]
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

/// Percent-decodes ASCII `%XX` sequences into UTF-8 text, preserving invalid sequences verbatim.
pub fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let Some(high) = hex_nibble(bytes[idx + 1])
            && let Some(low) = hex_nibble(bytes[idx + 2])
        {
            out.push((high << 4) | low);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8(out)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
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

#[cfg(windows)]
pub(crate) fn is_same_windows_file(src: &Path, dest: &Path, dest_meta: &Metadata) -> bool {
    if !dest_meta.is_file() {
        return false;
    }
    let (Ok(src_file), Ok(dest_file)) = (File::open(src), File::open(dest)) else {
        return false;
    };
    let (Some(src_id), Some(dest_id)) = (windows_file_id(&src_file), windows_file_id(&dest_file))
    else {
        return false;
    };
    src_id == dest_id
}

#[cfg(all(not(unix), not(windows)))]
fn is_same_windows_file(_src: &Path, _dest: &Path, _dest_meta: &Metadata) -> bool {
    false
}

/// Returns the parent directory of `path`, normalizing empty relative parents to `.`.
pub(crate) fn require_parent(path: &Path) -> Result<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(anyhow!("path has no parent directory: {}", path.display())),
    }
}

/// Treats `ErrorKind::NotFound` as `Ok(())` and attaches `action` context to other I/O errors.
pub(crate) fn ignore_not_found(result: io::Result<()>, action: &str, path: &Path) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("{action} {}", path.display())),
    }
}

fn user_base_dir(xdg_var: &str, fallback_segments: &[&str]) -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        if let Some(xdg) = non_empty_env_os(xdg_var) {
            return Some(PathBuf::from(xdg).join("weld"));
        }
        if let Some(home) = non_empty_env_os("HOME") {
            let mut path = PathBuf::from(home);
            path.extend(fallback_segments);
            return Some(path.join("weld"));
        }
    }
    #[cfg(windows)]
    {
        let _ = xdg_var;
        if let Some(local_app_data) = non_empty_env_os("LOCALAPPDATA") {
            return Some(PathBuf::from(local_app_data).join("weld"));
        }
        if let Some(profile) = non_empty_env_os("USERPROFILE") {
            let mut path = PathBuf::from(profile);
            path.extend(fallback_segments);
            return Some(path.join("weld"));
        }
    }
    None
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

fn is_non_empty_seg(seg: &&str) -> bool {
    !seg.is_empty()
}

pub(crate) fn match_segment(pat: &str, text: &str) -> bool {
    if pat.is_ascii() && text.is_ascii() {
        return match_segment_ascii(pat.as_bytes(), text.as_bytes());
    }
    match_segment_utf8(pat, text)
}

fn match_segment_ascii(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == text[ti] || pat[pi] == b'?') {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < pat.len() && pat[pi] == b'*' {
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
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_segment_utf8(pat: &str, text: &str) -> bool {
    let (mut pi, mut ti) = (pat, text);
    let mut star: Option<(&str, &str)> = None;
    while let Some(tc) = ti.chars().next() {
        if let Some(pc) = pi.chars().next()
            && (pc == tc || pc == '?')
        {
            pi = &pi[pc.len_utf8()..];
            ti = &ti[tc.len_utf8()..];
            continue;
        }
        if let Some(pc) = pi.chars().next()
            && pc == '*'
        {
            pi = &pi[1..];
            star = Some((pi, ti));
            continue;
        }
        if let Some((saved_pi, saved_ti)) = star
            && let Some(sc) = saved_ti.chars().next()
        {
            ti = &saved_ti[sc.len_utf8()..];
            pi = saved_pi;
            star = Some((saved_pi, ti));
            continue;
        }
        return false;
    }
    pi.bytes().all(|byte| byte == b'*')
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
    if fs::symlink_metadata(dest).is_ok_and(|meta| meta.is_dir() || is_symlink_or_reparse(&meta)) {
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
    match tmp.into_temp_path().persist(dest) {
        Ok(()) => Ok(()),
        Err(err) if err.error.kind() == ErrorKind::PermissionDenied => {
            clear_readonly_if_file(dest);
            err.path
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

#[cfg(windows)]
fn windows_file_id(file: &File) -> Option<(u32, u32, u32)> {
    let mut info: ByHandleFileInformation = unsafe { mem::zeroed() };
    // SAFETY: `file` owns a live handle for this call and `info` is valid for `ByHandleFileInformation`.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    (ok != 0).then_some((
        info.volume_serial_number,
        info.file_index_high,
        info.file_index_low,
    ))
}

#[cfg(not(unix))]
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
    match (
        canonicalize_clean(src_parent),
        canonicalize_clean(dest_parent),
    ) {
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
fn remove_reparse_or_symlink(path: &Path, _meta: &Metadata) -> Result<()> {
    remove_non_dir(path)
}

#[cfg(windows)]
fn remove_reparse_or_symlink(path: &Path, meta: &Metadata) -> Result<()> {
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 || meta.file_type().is_symlink_dir()
    {
        return ignore_not_found(fs::remove_dir(path), "remove dir link", path);
    }
    ignore_not_found(fs::remove_file(path), "remove symlink", path)
}

fn remove_non_dir(path: &Path) -> Result<()> {
    ignore_not_found(fs::remove_file(path), "remove file", path)
}

#[cfg(unix)]
fn make_non_dir_writable(_path: &Path, _meta: &Metadata) {}

#[cfg(not(unix))]
fn make_non_dir_writable(path: &Path, meta: &Metadata) {
    if !is_symlink_or_reparse(meta) {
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
fn make_dir_writable(dir: &Path, meta: &Metadata) {
    if meta.is_dir() {
        let _ = fs::set_permissions(
            dir,
            Permissions::from_mode(meta.permissions().mode() | 0o700),
        );
    }
}

#[cfg(not(unix))]
fn make_dir_writable(dir: &Path, meta: &Metadata) {
    if meta.is_dir() && !is_symlink_or_reparse(meta) {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(dir, permissions);
    }
}

fn make_tree_writable(dir: &Path) {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if is_symlink_or_reparse(&dir_meta) {
        return;
    }
    make_dir_writable(dir, &dir_meta);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            make_tree_writable(&path);
            continue;
        }
        #[cfg(not(unix))]
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !is_symlink_or_reparse(&meta)
        {
            make_non_dir_writable(&path, &meta);
        }
    }
}

#[cfg(windows)]
fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && rest.len() >= 3
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && rest.as_bytes()[2] == b'\\'
    {
        return PathBuf::from(rest);
    }
    path
}

#[cfg(windows)]
fn copy_dir_hardlinked(src: &Path, dest: &Path) -> Result<()> {
    let mut symlinks = Vec::new();
    copy_dir_hardlinked_inner(src, dest, &mut symlinks)?;
    for (target_path, link_target) in symlinks {
        create_symlink(strip_windows_verbatim(link_target), &target_path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn copy_dir_hardlinked_inner(
    src: &Path,
    dest: &Path,
    symlinks: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("create dir {}", dest.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read dir {}", src.display()))? {
        let entry = entry?;
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path)?;
        let target_path = dest.join(entry.file_name());
        if is_symlink_or_reparse(&meta) {
            symlinks.push((target_path, fs::read_link(&entry_path)?));
            continue;
        }
        if meta.is_dir() {
            copy_dir_hardlinked_inner(&entry_path, &target_path, symlinks)?;
            continue;
        }
        if meta.is_file() {
            link_or_copy_file(&entry_path, &target_path, false)?;
            continue;
        }
        bail!(
            "unsupported file type during directory copy: {}",
            entry_path.display()
        );
    }
    Ok(())
}

#[cfg(windows)]
#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: FileTime,
    last_access_time: FileTime,
    last_write_time: FileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[cfg(windows)]
struct HandleGuard(*mut c_void);

#[cfg(windows)]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid non-null handle returned by `CreateFileW`.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateDirectoryW(lp_path_name: *const u16, lp_security_attributes: *mut c_void) -> i32;
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *mut c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;
    fn DeviceIoControl(
        h_device: *mut c_void,
        dw_io_control_code: u32,
        lp_in_buffer: *const c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;
    fn GetFileInformationByHandle(
        h_file: *mut c_void,
        lp_file_information: *mut ByHandleFileInformation,
    ) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

#[cfg(windows)]
fn create_ntfs_junction(target: &Path, dest: &Path) -> Result<()> {
    let dest_wide = to_wide_null(dest.as_os_str());
    // SAFETY: `dest_wide` is NUL-terminated UTF-16 and security attributes is null.
    if unsafe { CreateDirectoryW(dest_wide.as_ptr(), ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("create junction dir {}", dest.display()));
    }
    if let Err(err) = set_junction_reparse_point(&dest_wide, target, dest) {
        let _ = fs::remove_dir(dest);
        return Err(err);
    }
    Ok(())
}

#[cfg(windows)]
fn set_junction_reparse_point(dest_wide: &[u16], target: &Path, dest: &Path) -> Result<()> {
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    let invalid_handle = (-1isize) as *mut c_void;
    let buffer = build_mount_point_buffer(target)?;
    // SAFETY: `dest_wide` is NUL-terminated UTF-16 and flags open the empty directory handle itself.
    let handle = unsafe {
        CreateFileW(
            dest_wide.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == invalid_handle {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("open junction dir {}", dest.display()));
    }
    let _guard = HandleGuard(handle);
    let mut returned = 0u32;
    // SAFETY: `handle` is live for this scope and `buffer` holds a valid `REPARSE_DATA_BUFFER`.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(),
            buffer.len() as u32,
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("set junction {} -> {}", dest.display(), target.display()));
    }
    Ok(())
}

#[cfg(windows)]
fn build_mount_point_buffer(target: &Path) -> Result<Vec<u8>> {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    let clean = canonicalize_clean(target)?;
    let print_name = clean.to_string_lossy().replace('/', "\\");
    let substitute_name = if let Some(unc) = print_name.strip_prefix(r"\\") {
        format!(r"\??\UNC\{unc}")
    } else {
        format!(r"\??\{print_name}")
    };
    let sub_u16: Vec<u16> = OsStr::new(&substitute_name).encode_wide().collect();
    let print_u16: Vec<u16> = OsStr::new(&print_name).encode_wide().collect();
    let sub_bytes = u16::try_from(
        sub_u16
            .len()
            .checked_mul(2)
            .context("junction path too long")?,
    )
    .context("junction substitute path too long")?;
    let print_bytes = u16::try_from(
        print_u16
            .len()
            .checked_mul(2)
            .context("junction path too long")?,
    )
    .context("junction print path too long")?;
    let print_offset = sub_bytes.checked_add(2).context("junction path too long")?;
    let data_len = 8u16
        .checked_add(print_offset)
        .and_then(|v| v.checked_add(print_bytes))
        .and_then(|v| v.checked_add(2))
        .context("junction reparse buffer too large")?;
    let mut buf = Vec::with_capacity(usize::from(data_len) + 8);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&print_offset.to_le_bytes());
    buf.extend_from_slice(&print_bytes.to_le_bytes());
    for unit in sub_u16
        .into_iter()
        .chain(iter::once(0))
        .chain(print_u16)
        .chain(iter::once(0))
    {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(buf)
}

#[cfg(windows)]
fn to_wide_null(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(iter::once(0)).collect()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
#[path = "../tests/unit_fs_util.rs"]
mod tests;
