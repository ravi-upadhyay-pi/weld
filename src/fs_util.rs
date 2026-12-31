use std::fmt::Display;
use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::fs::Permissions;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use sha2::Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;

const HASH_CHUNK_BYTES: usize = 64 * 1024;
const SHORT_HASH_HEX_LEN: usize = 8;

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

/// Streams a file in fixed chunks and returns `(blake3_hex, size_bytes)`.
pub fn blake3_file(path: &Path) -> Result<(String, u64)> {
    let mut hasher = blake3::Hasher::new();
    let size = stream_file(path, |chunk| {
        blake3::Hasher::update(&mut hasher, chunk);
    })?;
    Ok((blake3::Hasher::finalize(&hasher).to_hex().to_string(), size))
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
pub fn remove_if_exists(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if meta.is_dir() {
        make_tree_writable(path);
        fs::remove_dir_all(path).with_context(|| format!("remove dir {}", path.display()))?;
        return Ok(());
    }
    make_writable(path);
    fs::remove_file(path).with_context(|| format!("remove file {}", path.display()))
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
    let parent = require_parent(dest)?;
    fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)
        .with_context(|| format!("write temp for {}", dest.display()))?;
    set_file_mode(tmp.path(), executable)?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("sync temp for {}", dest.display()))?;
    remove_if_exists(dest)?;
    tmp.persist(dest)
        .map_err(|err| anyhow!("persist {}: {}", dest.display(), err.error))?;
    Ok(())
}

/// Marks `path` read-only, preserving executable permission when requested.
pub fn set_readonly_mode(path: &Path, executable: bool) -> Result<()> {
    apply_readonly_mode(path, executable)
}

/// Hardlinks `src` to `dest` on the same filesystem, falling back to an atomic copy.
/// Rejects symlink sources and never alters `src`'s permission bits.
pub fn link_or_copy_file(src: &Path, dest: &Path, executable: bool) -> Result<()> {
    let src_meta =
        fs::symlink_metadata(src).with_context(|| format!("stat source {}", src.display()))?;
    if !src_meta.is_file() {
        bail!("source is not a regular file: {}", src.display());
    }
    let parent = require_parent(dest)?;
    fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    remove_if_exists(dest)?;
    // Skip hardlinking if modes differ so we never mutate an immutable source inode.
    if is_executable(&src_meta) == executable && fs::hard_link(src, dest).is_ok() {
        return Ok(());
    }
    let mut reader = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    io::copy(&mut reader, &mut tmp)
        .with_context(|| format!("copy {} to {}", src.display(), dest.display()))?;
    set_file_mode(tmp.path(), executable)?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("sync temp for {}", dest.display()))?;
    tmp.persist(dest)
        .map_err(|err| anyhow!("persist {}: {}", dest.display(), err.error))?;
    Ok(())
}

/// Recursively copies a directory tree, preserving file executable bits and rejecting symlinks.
pub fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
    let src_meta = fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
    if !src_meta.is_dir() {
        bail!("source is not a directory: {}", src.display());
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
        }
    }
    Ok(())
}

/// Returns whether file metadata represents an executable file on this platform.
pub fn is_executable(meta: &Metadata) -> bool {
    platform_is_executable(meta)
}

/// Formats a dependency cycle from the repeated entry back to itself.
pub fn format_cycle<T: Display>(stack: &[T], repeated: &T) -> String {
    let repeated_text = repeated.to_string();
    let start = stack
        .iter()
        .position(|item| item.to_string() == repeated_text)
        .unwrap_or(0);
    let mut parts: Vec<String> = stack[start..].iter().map(ToString::to_string).collect();
    parts.push(repeated_text);
    parts.join(" -> ")
}

const HEX_DIGITS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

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
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("path has no parent directory: {}", path.display()))
}

#[cfg(unix)]
fn platform_is_executable(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn platform_is_executable(_meta: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn set_file_mode(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", path.display()))
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn apply_readonly_mode(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o555 } else { 0o444 };
    fs::set_permissions(path, Permissions::from_mode(mode))
        .with_context(|| format!("chmod readonly {}", path.display()))
}

#[cfg(not(unix))]
fn apply_readonly_mode(path: &Path, _executable: bool) -> Result<()> {
    let mut permissions = fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("set readonly {}", path.display()))
}

#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
    {
        let _ = fs::set_permissions(
            path,
            Permissions::from_mode(meta.permissions().mode() | 0o200),
        );
    }
}

#[cfg(not(unix))]
fn make_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
    {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

fn make_tree_writable(dir: &Path) {
    make_writable(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_dir()
        {
            make_tree_writable(&path);
        } else {
            make_writable(&path);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit_fs_util.rs"]
mod tests;
