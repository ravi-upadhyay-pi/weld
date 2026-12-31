use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::str;
use std::thread;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use flate2::read::DeflateDecoder;
use flate2::read::MultiGzDecoder;
use tar::Archive;
use tar::EntryType;
use tempfile::tempdir_in;

use crate::cache::LayeredCache;
use crate::cache::local::validate_symlink_map;
use crate::cache::local::validate_tree_symlink;
use crate::exec::staging::capture_directory;
use crate::fs_util::GZIP_MAGIC;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::create_symlink;
use crate::fs_util::lock_exec_spawn;
use crate::fs_util::set_file_mode;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

const ZIP_MAGIC: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const ZIP_EMPTY_MAGIC: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const XZ_MAGIC: [u8; 6] = [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LFH_SIG: u32 = 0x0403_4b50;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;
const ZIP_UNIX_OS: u16 = 3;
const MAX_SYMLINK_BYTES: u64 = 4096;

enum ArchiveFormat {
    TarGz,
    Zip,
    TarXz,
    TarZst,
}

#[derive(Default)]
struct ExtractTracker {
    dirs: BTreeSet<String>,
    entries: BTreeSet<String>,
    symlinks: BTreeMap<String, String>,
}

impl ExtractTracker {
    fn record_dir(&mut self, dest: &Path, rel: &str) -> Result<PathBuf> {
        if self.entries.contains(rel) {
            bail!("archive directory '{rel}' conflicts with existing file or symlink");
        }
        let target = check_no_symlinks(dest, rel)?;
        self.dirs.insert(rel.to_string());
        Ok(target)
    }

    fn record_entry(&mut self, dest: &Path, rel: &str) -> Result<PathBuf> {
        if self.dirs.contains(rel) || !self.entries.insert(rel.to_string()) {
            bail!("duplicate or conflicting archive entry '{rel}'");
        }
        let mut cursor = rel;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if self.entries.contains(parent) {
                bail!("archive entry '{rel}' traverses existing file or symlink '{parent}'");
            }
            self.dirs.insert(parent.to_string());
            cursor = parent;
        }
        check_no_symlinks(dest, rel)
    }

    fn record_symlink(&mut self, dest: &Path, rel: &str, target: &str) -> Result<()> {
        let link_path = self.record_entry(dest, rel)?;
        validate_tree_symlink(rel, target)?;
        if let Some(parent) = link_path.parent() {
            fs::create_dir_all(parent)?;
        }
        create_symlink(target, &link_path)?;
        self.symlinks.insert(rel.to_string(), target.to_string());
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        validate_symlink_map(&self.symlinks)
    }
}

/// Extracts `archive_path` into a temp directory under `exec_root` and captures it into CAS.
pub(crate) fn extract_archive_to_manifest(
    archive_path: &Path,
    strip_prefix: &str,
    format_hint: Option<&str>,
    exec_root: &Path,
    cache: &LayeredCache,
) -> Result<TreeManifest> {
    fs::create_dir_all(exec_root)?;
    let temp_dir = tempdir_in(exec_root)?;
    let kind = detect_archive_format(archive_path, format_hint)?;
    let norm_strip = if strip_prefix.is_empty() {
        String::new()
    } else {
        normalize_rel_path(strip_prefix)?
    };
    match kind {
        ArchiveFormat::TarGz => {
            let reader = MultiGzDecoder::new(File::open(archive_path)?);
            unpack_tar(reader, temp_dir.path(), &norm_strip)?;
        }
        ArchiveFormat::Zip => extract_zip(archive_path, temp_dir.path(), &norm_strip)?,
        ArchiveFormat::TarXz => unpack_piped_tar("xz", archive_path, temp_dir.path(), &norm_strip)?,
        ArchiveFormat::TarZst => {
            unpack_piped_tar("zstd", archive_path, temp_dir.path(), &norm_strip)?
        }
    }
    capture_directory(temp_dir.path(), cache)
}

fn detect_archive_format(path: &Path, hint: Option<&str>) -> Result<ArchiveFormat> {
    let mut header = [0u8; 6];
    let mut file = File::open(path)?;
    let count = file.read(&mut header)?;
    let slice = &header[..count];
    if slice.starts_with(&GZIP_MAGIC) {
        return Ok(ArchiveFormat::TarGz);
    }
    if slice.starts_with(&ZIP_MAGIC) || slice.starts_with(&ZIP_EMPTY_MAGIC) {
        return Ok(ArchiveFormat::Zip);
    }
    if slice.starts_with(&XZ_MAGIC) {
        return Ok(ArchiveFormat::TarXz);
    }
    if slice.starts_with(&ZSTD_MAGIC) {
        return Ok(ArchiveFormat::TarZst);
    }
    match hint {
        Some("tar.gz" | "tgz") => Ok(ArchiveFormat::TarGz),
        Some("zip") => Ok(ArchiveFormat::Zip),
        Some("tar.xz" | "txz") => Ok(ArchiveFormat::TarXz),
        Some("tar.zst" | "tzst") => Ok(ArchiveFormat::TarZst),
        _ => bail!("unrecognized archive format for {}", path.display()),
    }
}

fn unpack_piped_tar(tool: &str, archive_path: &Path, dest: &Path, strip: &str) -> Result<()> {
    let mut cmd = Command::new(tool);
    cmd.args(["-dc"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = {
        let _spawn_guard = lock_exec_spawn();
        cmd.spawn()
    }
    .with_context(|| format!("spawn {tool} for {}", archive_path.display()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("{tool} missing stdout pipe"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("{tool} missing stderr pipe"))?;
    let (unpack_result, stderr_bytes) = thread::scope(|scope| {
        let stderr_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        let unpacked = unpack_tar(stdout, dest, strip);
        let collected = stderr_handle.join().unwrap_or_default();
        (unpacked, collected)
    });
    let status = child.wait()?;
    unpack_result?;
    if !status.success() {
        bail!(
            "{tool} decompression failed ({}): {}",
            status,
            String::from_utf8_lossy(&stderr_bytes).trim()
        );
    }
    Ok(())
}

fn unpack_tar<R: Read>(reader: R, dest: &Path, strip: &str) -> Result<()> {
    let mut archive = Archive::new(reader);
    let mut tracker = ExtractTracker::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.to_string_lossy().replace('\\', "/");
        let Some(rel) = strip_archive_path(&raw_path, strip)? else {
            continue;
        };
        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);
        if entry_type == EntryType::Directory {
            let target_path = tracker.record_dir(dest, &rel)?;
            fs::create_dir_all(&target_path)?;
            continue;
        }
        if entry_type == EntryType::Symlink {
            let link_name = entry
                .link_name()?
                .ok_or_else(|| anyhow!("tar symlink '{rel}' missing target"))?;
            let link_str = link_name.to_string_lossy().to_string();
            tracker.record_symlink(dest, &rel, &link_str)?;
            continue;
        }
        if entry_type == EntryType::Link {
            let link_name = entry
                .link_name()?
                .ok_or_else(|| anyhow!("tar hardlink '{rel}' missing target"))?;
            let link_raw = link_name.to_string_lossy().replace('\\', "/");
            let Some(src_rel) = strip_archive_path(&link_raw, strip)? else {
                bail!("tar hardlink '{rel}' points outside strip_prefix");
            };
            let src_path = check_no_symlinks(dest, &src_rel)?;
            if !fs::symlink_metadata(&src_path).is_ok_and(|meta| meta.is_file()) {
                bail!("tar hardlink '{rel}' target '{src_rel}' is not an extracted regular file");
            }
            let target_path = tracker.record_entry(dest, &rel)?;
            if let Some(parent) = target_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::hard_link(&src_path, &target_path)?;
            continue;
        }
        if entry_type == EntryType::Regular || entry_type == EntryType::Continuous {
            let target_path = tracker.record_entry(dest, &rel)?;
            if let Some(parent) = target_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&target_path)?;
            io::copy(&mut entry, &mut out)?;
            set_file_mode(&target_path, (mode & 0o111) != 0)?;
        }
    }
    tracker.finish()
}

fn extract_zip(archive_path: &Path, dest: &Path, strip: &str) -> Result<()> {
    let mut file = File::open(archive_path)?;
    let len = file.metadata()?.len();
    if len < 22 {
        bail!("zip archive is truncated ({len} bytes)");
    }
    let tail_len = len.min(65_557) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;
    let eocd_pos = find_eocd(&tail).ok_or_else(|| anyhow!("zip EOCD record not found"))?;
    let eocd_comment_len = read_u16(&tail, eocd_pos + 20)? as usize;
    if eocd_pos + 22 + eocd_comment_len != tail.len() {
        bail!("invalid zip EOCD comment length");
    }
    let disk_num = read_u16(&tail, eocd_pos + 4)?;
    let cd_disk = read_u16(&tail, eocd_pos + 6)?;
    let entries_on_disk = read_u16(&tail, eocd_pos + 8)?;
    let total_entries = read_u16(&tail, eocd_pos + 10)?;
    let cd_size = read_u32(&tail, eocd_pos + 12)?;
    let cd_offset = read_u32(&tail, eocd_pos + 16)?;
    if disk_num == u16::MAX
        || cd_disk == u16::MAX
        || entries_on_disk == u16::MAX
        || total_entries == u16::MAX
        || cd_size == u32::MAX
        || cd_offset == u32::MAX
    {
        bail!("ZIP64 archives are not supported");
    }
    let cd_end = (cd_offset as u64)
        .checked_add(cd_size as u64)
        .ok_or_else(|| anyhow!("zip central directory offset overflow"))?;
    if cd_end > len {
        bail!("zip central directory extends past end of archive");
    }
    file.seek(SeekFrom::Start(cd_offset as u64))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;
    let mut tracker = ExtractTracker::default();
    let mut cursor = 0usize;
    for _ in 0..total_entries {
        if read_u32(&cd, cursor)? != ZIP_CD_SIG {
            bail!("invalid zip central directory signature");
        }
        let version_made_by = read_u16(&cd, cursor + 4)?;
        let method = read_u16(&cd, cursor + 10)?;
        let comp_size = read_u32(&cd, cursor + 20)? as u64;
        let name_len = read_u16(&cd, cursor + 28)? as usize;
        let extra_len = read_u16(&cd, cursor + 30)? as usize;
        let comment_len = read_u16(&cd, cursor + 32)? as usize;
        let ext_attr = read_u32(&cd, cursor + 38)?;
        let local_offset = read_u32(&cd, cursor + 42)? as u64;
        let name_start = cursor
            .checked_add(46)
            .ok_or_else(|| anyhow!("zip central directory entry overflow"))?;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| anyhow!("zip entry name overflow"))?;
        let name_bytes = cd
            .get(name_start..name_end)
            .ok_or_else(|| anyhow!("truncated zip entry name"))?;
        let raw_name = str::from_utf8(name_bytes).context("non-UTF-8 zip entry name")?;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|pos| pos.checked_add(comment_len))
            .filter(|pos| *pos <= cd.len())
            .ok_or_else(|| anyhow!("truncated zip central directory entry"))?;
        cursor = next_cursor;
        let normalized_name = raw_name.replace('\\', "/");
        let is_unix = (version_made_by >> 8) == ZIP_UNIX_OS;
        let unix_mode = if is_unix { (ext_attr >> 16) as u16 } else { 0 };
        let is_dir =
            normalized_name.ends_with('/') || (is_unix && (unix_mode & 0o170000) == 0o040000);
        let Some(rel) = strip_archive_path(&normalized_name, strip)? else {
            continue;
        };
        if is_dir {
            let target_path = tracker.record_dir(dest, &rel)?;
            fs::create_dir_all(&target_path)?;
            continue;
        }
        let data_offset = seek_zip_entry_data(&mut file, len, local_offset, comp_size)?;
        file.seek(SeekFrom::Start(data_offset))?;
        if is_unix && (unix_mode & 0o170000) == 0o120000 {
            let mut payload = Vec::new();
            read_zip_stream(
                &mut file,
                comp_size,
                method,
                MAX_SYMLINK_BYTES,
                &mut payload,
            )?;
            let link_target = String::from_utf8(payload).context("non-UTF-8 zip symlink target")?;
            tracker.record_symlink(dest, &rel, &link_target)?;
            continue;
        }
        let target_path = tracker.record_entry(dest, &rel)?;
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = File::create(&target_path)?;
        stream_zip_to_writer(&mut file, comp_size, method, &mut out)?;
        set_file_mode(&target_path, is_unix && (unix_mode & 0o111) != 0)?;
    }
    tracker.finish()
}

fn seek_zip_entry_data(
    file: &mut File,
    archive_len: u64,
    local_offset: u64,
    comp_size: u64,
) -> Result<u64> {
    if local_offset
        .checked_add(30)
        .is_none_or(|end| end > archive_len)
    {
        bail!("zip local header offset out of bounds");
    }
    file.seek(SeekFrom::Start(local_offset))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    if read_u32(&header, 0)? != ZIP_LFH_SIG {
        bail!("invalid zip local file header signature");
    }
    let name_len = read_u16(&header, 26)? as u64;
    let extra_len = read_u16(&header, 28)? as u64;
    let data_offset = local_offset
        .checked_add(30)
        .and_then(|pos| pos.checked_add(name_len))
        .and_then(|pos| pos.checked_add(extra_len))
        .ok_or_else(|| anyhow!("zip local data offset overflow"))?;
    let data_end = data_offset
        .checked_add(comp_size)
        .ok_or_else(|| anyhow!("zip entry data range overflow"))?;
    if data_end > archive_len {
        bail!("zip entry payload extends past end of archive");
    }
    Ok(data_offset)
}

fn stream_zip_to_writer(
    file: &mut File,
    comp_size: u64,
    method: u16,
    writer: &mut impl Write,
) -> Result<()> {
    let mut limited = Read::by_ref(file).take(comp_size);
    match method {
        ZIP_METHOD_STORE => {
            io::copy(&mut limited, writer)?;
        }
        ZIP_METHOD_DEFLATE => {
            let mut decoder = DeflateDecoder::new(limited);
            io::copy(&mut decoder, writer)?;
        }
        other => bail!("unsupported zip compression method {other}"),
    }
    Ok(())
}

fn read_zip_stream(
    file: &mut File,
    comp_size: u64,
    method: u16,
    max_bytes: u64,
    out: &mut Vec<u8>,
) -> Result<()> {
    let limited = Read::by_ref(file).take(comp_size);
    match method {
        ZIP_METHOD_STORE => {
            limited.take(max_bytes + 1).read_to_end(out)?;
        }
        ZIP_METHOD_DEFLATE => {
            DeflateDecoder::new(limited)
                .take(max_bytes + 1)
                .read_to_end(out)?;
        }
        other => bail!("unsupported zip compression method {other}"),
    }
    if out.len() as u64 > max_bytes {
        bail!("zip symlink target exceeds {max_bytes} bytes");
    }
    Ok(())
}

fn strip_archive_path(raw: &str, strip: &str) -> Result<Option<String>> {
    let trimmed = raw.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    let norm = normalize_rel_path(trimmed)?;
    if strip.is_empty() {
        return Ok(Some(norm));
    }
    if norm == strip {
        return Ok(None);
    }
    Ok(norm
        .strip_prefix(&format!("{strip}/"))
        .map(ToString::to_string))
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < 22 {
        return None;
    }
    (0..=tail.len() - 22)
        .rev()
        .find(|&pos| read_u32(tail, pos).ok() == Some(ZIP_EOCD_SIG))
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| anyhow!("zip u16 offset overflow"))?;
    let slice: [u8; 2] = bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("truncated zip u16 field"))?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| anyhow!("zip u32 offset overflow"))?;
    let slice: [u8; 4] = bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("truncated zip u32 field"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}
