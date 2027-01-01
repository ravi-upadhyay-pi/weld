use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::io::BufReader;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::str;
use std::thread;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use flate2::Crc;
use flate2::read::DeflateDecoder;
use flate2::read::MultiGzDecoder;
use tar::Archive;
use tar::EntryType;

use crate::cache::LayeredCache;
use crate::fs_util::GZIP_MAGIC;
use crate::fs_util::lock_exec_spawn;
use crate::fs_util::sha256_bytes;
use crate::fs_util::validate_symlink_map;
use crate::fs_util::validate_tree_symlink;
use crate::model::Digest;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

const ZIP_MAGIC: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const ZIP_EMPTY_MAGIC: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const XZ_MAGIC: [u8; 6] = [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const TAR_USTAR_OFFSET: usize = 257;
const TAR_USTAR_MAGIC: [u8; 5] = *b"ustar";
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LFH_SIG: u32 = 0x0403_4b50;
const ZIP_FLAG_ENCRYPTED: u16 = 1;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;
const ZIP_UNIX_OS: u16 = 3;
const MAX_SYMLINK_BYTES: u64 = 4096;

enum ArchiveFormat {
    Tar,
    TarGz,
    Zip,
    TarXz,
    TarZst,
}

struct ZipCdEntry<'a> {
    raw_name: &'a str,
    version_made_by: u16,
    flags: u16,
    method: u16,
    expected_crc: u32,
    comp_size: u64,
    uncomp_size: u64,
    ext_attr: u32,
    local_offset: u64,
}

/// Streams archive entries directly into local CAS without extracting into a temporary directory.
pub(crate) fn extract_archive_to_manifest(
    archive_path: &Path,
    strip_prefix: &str,
    format_hint: Option<&str>,
    cache: &LayeredCache,
) -> Result<TreeManifest> {
    let (kind, mut file) = detect_archive_format(archive_path, format_hint)?;
    let norm_strip = if strip_prefix.is_empty() {
        String::new()
    } else {
        normalize_rel_path(strip_prefix)?
    };
    match kind {
        ArchiveFormat::Tar => {
            file.seek(SeekFrom::Start(0))?;
            unpack_tar(BufReader::new(file), &norm_strip, cache)
        }
        ArchiveFormat::TarGz => {
            file.seek(SeekFrom::Start(0))?;
            unpack_tar(MultiGzDecoder::new(file), &norm_strip, cache)
        }
        ArchiveFormat::Zip => extract_zip(&mut file, &norm_strip, cache),
        ArchiveFormat::TarXz => {
            file.seek(SeekFrom::Start(0))?;
            unpack_piped_tar("xz", file, archive_path, &norm_strip, cache)
        }
        ArchiveFormat::TarZst => {
            file.seek(SeekFrom::Start(0))?;
            unpack_piped_tar("zstd", file, archive_path, &norm_strip, cache)
        }
    }
}

fn detect_archive_format(path: &Path, hint: Option<&str>) -> Result<(ArchiveFormat, File)> {
    let mut header = [0u8; TAR_USTAR_OFFSET + TAR_USTAR_MAGIC.len()];
    let mut file = File::open(path)?;
    let mut count = 0usize;
    while count < header.len() {
        match file.read(&mut header[count..]) {
            Ok(0) => break,
            Ok(read) => count += read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let slice = &header[..count];
    if slice.starts_with(&GZIP_MAGIC) {
        return Ok((ArchiveFormat::TarGz, file));
    }
    if slice.starts_with(&ZIP_MAGIC) || slice.starts_with(&ZIP_EMPTY_MAGIC) {
        return Ok((ArchiveFormat::Zip, file));
    }
    if slice.starts_with(&XZ_MAGIC) {
        return Ok((ArchiveFormat::TarXz, file));
    }
    if slice.starts_with(&ZSTD_MAGIC) {
        return Ok((ArchiveFormat::TarZst, file));
    }
    if slice.len() >= TAR_USTAR_OFFSET + TAR_USTAR_MAGIC.len()
        && slice[TAR_USTAR_OFFSET..TAR_USTAR_OFFSET + TAR_USTAR_MAGIC.len()] == TAR_USTAR_MAGIC
    {
        return Ok((ArchiveFormat::Tar, file));
    }
    let kind = match hint {
        Some("tar") => ArchiveFormat::Tar,
        Some("tar.gz" | "tgz") => ArchiveFormat::TarGz,
        Some("zip") => ArchiveFormat::Zip,
        Some("tar.xz" | "txz") => ArchiveFormat::TarXz,
        Some("tar.zst" | "tzst") => ArchiveFormat::TarZst,
        _ => bail!("unrecognized archive format for {}", path.display()),
    };
    Ok((kind, file))
}

fn unpack_piped_tar(
    tool: &str,
    file: File,
    archive_path: &Path,
    strip: &str,
    cache: &LayeredCache,
) -> Result<TreeManifest> {
    let mut cmd = Command::new(tool);
    cmd.args(["-dc"])
        .stdin(Stdio::from(file))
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
    let (unpack_result, wait_result, stderr_bytes) = thread::scope(|scope| {
        let stderr_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        let unpacked = unpack_tar(BufReader::new(stdout), strip, cache);
        let waited = wait_or_kill_child(&mut child, unpacked.is_err());
        let collected = stderr_handle.join().unwrap_or_default();
        (unpacked, waited, collected)
    });
    let (status, killed) = wait_result?;
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    let stderr_trimmed = stderr_text.trim();
    let format_failure = || {
        if stderr_trimmed.is_empty() {
            format!("{tool} decompression failed ({status})")
        } else {
            format!("{tool} decompression failed ({status}): {stderr_trimmed}")
        }
    };
    match unpack_result {
        Ok(manifest) if status.success() => Ok(manifest),
        Ok(_) => bail!("{}", format_failure()),
        Err(err)
            if !status.success()
                && (!stderr_trimmed.is_empty() || (!killed && !is_sigpipe(status))) =>
        {
            Err(err.context(format_failure()))
        }
        Err(err) => Err(err),
    }
}

fn wait_or_kill_child(child: &mut Child, should_kill: bool) -> Result<(ExitStatus, bool)> {
    let mut killed = false;
    if should_kill && child.try_wait()?.is_none() {
        let _ = child.kill();
        killed = true;
    }
    Ok((child.wait()?, killed))
}

#[cfg(unix)]
fn is_sigpipe(status: ExitStatus) -> bool {
    status.signal() == Some(libc::SIGPIPE)
}

#[cfg(not(unix))]
fn is_sigpipe(_status: ExitStatus) -> bool {
    false
}

fn unpack_tar<R: Read>(reader: R, strip: &str, cache: &LayeredCache) -> Result<TreeManifest> {
    let mut archive = Archive::new(reader);
    let mut tracker = ExtractTracker::new(true);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry
            .path()?
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF-8 tar entry path"))?
            .replace('\\', "/");
        let Some(rel) = strip_archive_path(&raw_path, strip)? else {
            continue;
        };
        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);
        if entry_type == EntryType::Directory {
            tracker.record_dir(&rel)?;
            continue;
        }
        if entry_type == EntryType::Symlink {
            let target = read_tar_link_target(&entry, &rel, "symlink")?;
            tracker.record_symlink(&rel, &target)?;
            continue;
        }
        if entry_type == EntryType::Link {
            let link_raw = read_tar_link_target(&entry, &rel, "hardlink")?.replace('\\', "/");
            let Some(src_rel) = strip_archive_path(&link_raw, strip)? else {
                bail!("tar hardlink '{rel}' points outside strip_prefix");
            };
            tracker.record_hardlink(&rel, &src_rel)?;
            continue;
        }
        if entry_type == EntryType::Regular || entry_type == EntryType::Continuous {
            let executable = (mode & 0o111) != 0;
            let digest = cache.local().put_reader_with_mode(&mut entry, executable)?;
            tracker.record_file(&rel, digest, executable)?;
        }
    }
    // Drain trailing tar padding and compressed trailers so piped decompressors exit cleanly and verify checksums.
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    tracker.finish()
}

fn extract_zip(file: &mut File, strip: &str, cache: &LayeredCache) -> Result<TreeManifest> {
    let len = file.metadata()?.len();
    let (cd, total_entries) = read_zip_central_directory(file, len)?;
    let mut tracker = ExtractTracker::new(false);
    let mut cursor = 0usize;
    for _ in 0..total_entries {
        let entry = parse_zip_cd_entry(&cd, &mut cursor)?;
        let normalized_name = entry.raw_name.replace('\\', "/");
        let is_unix = (entry.version_made_by >> 8) == ZIP_UNIX_OS;
        let unix_mode = if is_unix {
            (entry.ext_attr >> 16) as u16
        } else {
            0
        };
        let is_dir =
            normalized_name.ends_with('/') || (is_unix && (unix_mode & 0o170000) == 0o040000);
        let Some(rel) = strip_archive_path(&normalized_name, strip)? else {
            continue;
        };
        if is_dir {
            tracker.record_dir(&rel)?;
            continue;
        }
        if entry.flags & ZIP_FLAG_ENCRYPTED != 0 {
            bail!("encrypted zip entry '{rel}' is not supported");
        }
        seek_zip_entry_data(file, len, entry.local_offset, entry.comp_size)?;
        if is_unix && (unix_mode & 0o170000) == 0o120000 {
            let payload = read_zip_symlink(file, &entry)?;
            let link_target = String::from_utf8(payload).context("non-UTF-8 zip symlink target")?;
            tracker.record_symlink(&rel, &link_target)?;
            continue;
        }
        let executable = is_unix && (unix_mode & 0o111) != 0;
        let digest = store_zip_entry(file, &entry, executable, cache)?;
        tracker.record_file(&rel, digest, executable)?;
    }
    tracker.finish()
}

fn read_zip_central_directory(file: &mut File, len: u64) -> Result<(Vec<u8>, u16)> {
    if len < 22 {
        bail!("zip archive is truncated ({len} bytes)");
    }
    let tail_len = len.min(65_557) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;
    let eocd_pos = find_eocd(&tail).ok_or_else(|| anyhow!("zip EOCD record not found"))?;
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
    if disk_num != 0 || cd_disk != 0 || entries_on_disk != total_entries {
        bail!("multi-disk ZIP archives are not supported");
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
    Ok((cd, total_entries))
}

fn read_tar_link_target<R: Read>(
    entry: &tar::Entry<'_, R>,
    rel: &str,
    kind: &str,
) -> Result<String> {
    let link_name = entry
        .link_name()?
        .ok_or_else(|| anyhow!("tar {kind} '{rel}' missing target"))?;
    link_name
        .to_str()
        .map(ToString::to_string)
        .ok_or_else(|| anyhow!("non-UTF-8 tar {kind} target at '{rel}'"))
}

fn parse_zip_cd_entry<'a>(cd: &'a [u8], cursor: &mut usize) -> Result<ZipCdEntry<'a>> {
    let base = *cursor;
    if read_u32(cd, base)? != ZIP_CD_SIG {
        bail!("invalid zip central directory signature");
    }
    let version_made_by = read_u16(cd, base + 4)?;
    let flags = read_u16(cd, base + 8)?;
    let method = read_u16(cd, base + 10)?;
    let expected_crc = read_u32(cd, base + 16)?;
    let comp_size_raw = read_u32(cd, base + 20)?;
    let uncomp_size_raw = read_u32(cd, base + 24)?;
    let name_len = read_u16(cd, base + 28)? as usize;
    let extra_len = read_u16(cd, base + 30)? as usize;
    let comment_len = read_u16(cd, base + 32)? as usize;
    let disk_start = read_u16(cd, base + 34)?;
    let ext_attr = read_u32(cd, base + 38)?;
    let local_offset_raw = read_u32(cd, base + 42)?;
    if comp_size_raw == u32::MAX
        || uncomp_size_raw == u32::MAX
        || disk_start == u16::MAX
        || local_offset_raw == u32::MAX
    {
        bail!("ZIP64 archives are not supported");
    }
    let comp_size = comp_size_raw as u64;
    let uncomp_size = uncomp_size_raw as u64;
    let local_offset = local_offset_raw as u64;
    let name_start = base
        .checked_add(46)
        .ok_or_else(|| anyhow!("zip central directory entry overflow"))?;
    let name_end = name_start
        .checked_add(name_len)
        .ok_or_else(|| anyhow!("zip entry name overflow"))?;
    let name_bytes = cd
        .get(name_start..name_end)
        .ok_or_else(|| anyhow!("truncated zip entry name"))?;
    let raw_name = str::from_utf8(name_bytes).context("non-UTF-8 zip entry name")?;
    *cursor = name_end
        .checked_add(extra_len)
        .and_then(|pos| pos.checked_add(comment_len))
        .filter(|pos| *pos <= cd.len())
        .ok_or_else(|| anyhow!("truncated zip central directory entry"))?;
    Ok(ZipCdEntry {
        raw_name,
        version_made_by,
        flags,
        method,
        expected_crc,
        comp_size,
        uncomp_size,
        ext_attr,
        local_offset,
    })
}

fn seek_zip_entry_data(
    file: &mut File,
    archive_len: u64,
    local_offset: u64,
    comp_size: u64,
) -> Result<()> {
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
    if read_u16(&header, 6)? & ZIP_FLAG_ENCRYPTED != 0 {
        bail!("encrypted zip local entry is not supported");
    }
    let skip_len = read_u16(&header, 26)? as u64 + read_u16(&header, 28)? as u64;
    let data_offset = local_offset
        .checked_add(30)
        .and_then(|pos| pos.checked_add(skip_len))
        .ok_or_else(|| anyhow!("zip local data offset overflow"))?;
    let data_end = data_offset
        .checked_add(comp_size)
        .ok_or_else(|| anyhow!("zip entry data range overflow"))?;
    if data_end > archive_len {
        bail!("zip entry payload extends past end of archive");
    }
    if skip_len > 0 {
        file.seek(SeekFrom::Current(skip_len as i64))?;
    }
    Ok(())
}

fn store_zip_entry(
    file: &mut File,
    entry: &ZipCdEntry<'_>,
    executable: bool,
    cache: &LayeredCache,
) -> Result<Digest> {
    with_zip_entry_reader(
        file,
        entry,
        entry.uncomp_size.saturating_add(1),
        |mut reader| {
            let digest = cache
                .local()
                .put_reader_with_mode(&mut reader, executable)?;
            let size = digest.size_bytes;
            Ok((digest, size))
        },
    )
}

fn read_zip_symlink(file: &mut File, entry: &ZipCdEntry<'_>) -> Result<Vec<u8>> {
    with_zip_entry_reader(file, entry, MAX_SYMLINK_BYTES.saturating_add(1), |reader| {
        let mut payload = Vec::new();
        reader.read_to_end(&mut payload)?;
        if payload.len() as u64 > MAX_SYMLINK_BYTES {
            bail!("zip symlink target exceeds {MAX_SYMLINK_BYTES} bytes");
        }
        let size = payload.len() as u64;
        Ok((payload, size))
    })
}

fn with_zip_entry_reader<T>(
    file: &mut File,
    entry: &ZipCdEntry<'_>,
    limit: u64,
    consume: impl FnOnce(&mut dyn Read) -> Result<(T, u64)>,
) -> Result<T> {
    let limited = Read::by_ref(file).take(entry.comp_size);
    let (value, actual_size, actual_crc) = match entry.method {
        ZIP_METHOD_STORE => run_crc_reader(limited.take(limit), consume)?,
        ZIP_METHOD_DEFLATE => run_crc_reader(DeflateDecoder::new(limited).take(limit), consume)?,
        other => bail!("unsupported zip compression method {other}"),
    };
    verify_zip_entry_integrity(
        actual_size,
        entry.uncomp_size,
        actual_crc,
        entry.expected_crc,
    )?;
    Ok(value)
}

fn run_crc_reader<T>(
    inner: impl Read,
    consume: impl FnOnce(&mut dyn Read) -> Result<(T, u64)>,
) -> Result<(T, u64, u32)> {
    let mut reader = CrcReader::new(inner);
    let (value, size) = consume(&mut reader)?;
    Ok((value, size, reader.sum()))
}

fn verify_zip_entry_integrity(
    actual_size: u64,
    expected_size: u64,
    actual_crc: u32,
    expected_crc: u32,
) -> Result<()> {
    if actual_size != expected_size {
        bail!("zip entry size mismatch: expected {expected_size} bytes, got {actual_size}");
    }
    if actual_crc != expected_crc {
        bail!("zip entry CRC-32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}");
    }
    Ok(())
}

struct CrcReader<R> {
    inner: R,
    crc: Crc,
}

impl<R> CrcReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            crc: Crc::new(),
        }
    }

    fn sum(&self) -> u32 {
        self.crc.sum()
    }
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.crc.update(&buf[..count]);
        Ok(count)
    }
}

struct ExtractTracker {
    track_hardlinks: bool,
    dirs: BTreeSet<String>,
    entries: BTreeSet<String>,
    symlinks: BTreeMap<String, String>,
    regular_files: BTreeMap<String, (Digest, bool)>,
    tree_entries: Vec<TreeEntry>,
}

impl ExtractTracker {
    fn new(track_hardlinks: bool) -> Self {
        Self {
            track_hardlinks,
            dirs: BTreeSet::new(),
            entries: BTreeSet::new(),
            symlinks: BTreeMap::new(),
            regular_files: BTreeMap::new(),
            tree_entries: Vec::new(),
        }
    }

    fn record_dir(&mut self, rel: &str) -> Result<()> {
        if self.entries.contains(rel) {
            bail!("archive directory '{rel}' conflicts with existing file or symlink");
        }
        self.record_ancestors(rel, "archive directory")?;
        self.dirs.insert(rel.to_string());
        Ok(())
    }

    fn record_entry(&mut self, rel: &str) -> Result<()> {
        if self.dirs.contains(rel) || !self.entries.insert(rel.to_string()) {
            bail!("duplicate or conflicting archive entry '{rel}'");
        }
        self.record_ancestors(rel, "archive entry")
    }

    fn record_ancestors(&mut self, rel: &str, kind: &str) -> Result<()> {
        let mut cursor = rel;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if self.dirs.contains(parent) {
                return Ok(());
            }
            if self.entries.contains(parent) {
                bail!("{kind} '{rel}' traverses existing file or symlink '{parent}'");
            }
            self.dirs.insert(parent.to_string());
            cursor = parent;
        }
        Ok(())
    }

    fn record_file(&mut self, rel: &str, digest: Digest, executable: bool) -> Result<()> {
        self.record_entry(rel)?;
        if self.track_hardlinks {
            self.regular_files
                .insert(rel.to_string(), (digest.clone(), executable));
        }
        self.tree_entries.push(TreeEntry {
            rel_path: rel.to_string(),
            digest,
            executable,
            symlink_target: None,
        });
        Ok(())
    }

    fn record_hardlink(&mut self, rel: &str, src_rel: &str) -> Result<()> {
        let Some((digest, executable)) = self.regular_files.get(src_rel).cloned() else {
            bail!("tar hardlink '{rel}' target '{src_rel}' is not an extracted regular file");
        };
        self.record_file(rel, digest, executable)
    }

    fn record_symlink(&mut self, rel: &str, target: &str) -> Result<()> {
        self.record_entry(rel)?;
        validate_tree_symlink(rel, target)?;
        self.symlinks.insert(rel.to_string(), target.to_string());
        self.tree_entries.push(TreeEntry {
            rel_path: rel.to_string(),
            digest: Digest {
                sha256: sha256_bytes(target.as_bytes()),
                size_bytes: target.len() as u64,
            },
            executable: false,
            symlink_target: Some(target.to_string()),
        });
        Ok(())
    }

    fn finish(self) -> Result<TreeManifest> {
        validate_symlink_map(&self.symlinks)?;
        TreeManifest::from_entries(self.tree_entries)
    }
}

fn strip_archive_path(raw: &str, strip: &str) -> Result<Option<String>> {
    if raw.starts_with('/') {
        bail!("absolute archive path '{raw}' is not allowed");
    }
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
        .strip_prefix(strip)
        .and_then(|rest| rest.strip_prefix('/'))
        .map(ToString::to_string))
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < 22 {
        return None;
    }
    (0..=tail.len() - 22).rev().find(|&pos| {
        read_u32(tail, pos).ok() == Some(ZIP_EOCD_SIG)
            && read_u16(tail, pos + 20)
                .ok()
                .is_some_and(|comment_len| pos + 22 + comment_len as usize == tail.len())
    })
}

fn read_le_bytes<const N: usize>(bytes: &[u8], offset: usize, label: &str) -> Result<[u8; N]> {
    let end = offset
        .checked_add(N)
        .ok_or_else(|| anyhow!("zip {label} offset overflow"))?;
    bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("truncated zip {label} field"))?
        .try_into()
        .map_err(Into::into)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(read_le_bytes(bytes, offset, "u16")?))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_le_bytes(bytes, offset, "u32")?))
}
