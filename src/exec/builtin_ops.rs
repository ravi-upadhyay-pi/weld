use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use flate2::read::DeflateDecoder;
use flate2::read::GzDecoder;
use tar::Archive;
use tar::EntryType;
use tempfile::NamedTempFile;
use tempfile::tempdir_in;

use crate::cache::CasStore;
use crate::cache::LayeredCache;
use crate::cache::local::validate_tree_symlink;
use crate::exec::local::render_cmd_string;
use crate::exec::staging::capture_directory;
use crate::exec::staging::declared_output_path;
use crate::fs_util::atomic_write_bytes;
use crate::fs_util::sha256_file;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::WriteContent;
use crate::model::label::normalize_rel_path;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const ZIP_MAGIC: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const XZ_MAGIC: [u8; 6] = [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LFH_SIG: u32 = 0x0403_4b50;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

/// Executes any built-in in-process `ActionKind` (everything except `ActionKind::Run`).
pub fn execute_builtin_action(
    owner: &ConfiguredLabel,
    action: &ActionSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    exec_root: &Path,
    cache: &LayeredCache,
) -> Result<BTreeMap<String, ArtifactValue>> {
    match &action.kind {
        ActionKind::Write {
            output_idx,
            content,
            executable,
            ..
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let text = match content {
                WriteContent::Text(raw) => raw.clone(),
                WriteContent::CmdArgs(spec) => render_cmd_string(spec, exec_root)?,
            };
            let dest = declared_output_path(exec_root, owner, action.idx, output)?;
            atomic_write_bytes(&dest, text.as_bytes(), *executable)?;
            let digest = cache.put_bytes(text.as_bytes())?;
            Ok(single_output(
                output,
                ArtifactValue::File {
                    digest,
                    executable: *executable,
                },
            ))
        }
        ActionKind::WriteJson {
            output_idx,
            value,
            pretty,
            ..
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let bytes = if *pretty {
                serde_json::to_vec_pretty(value)?
            } else {
                serde_json::to_vec(value)?
            };
            let digest = cache.put_bytes(&bytes)?;
            Ok(single_output(
                output,
                ArtifactValue::File {
                    digest,
                    executable: false,
                },
            ))
        }
        ActionKind::CopyFile { src, output_idx } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let value = require_input(inputs, src)?;
            Ok(single_output(output, value.clone()))
        }
        ActionKind::SymlinkedDir {
            entries,
            output_idx,
        }
        | ActionKind::CopiedDir {
            entries,
            output_idx,
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let manifest = build_dir_manifest(entries, inputs)?;
            Ok(single_output(output, ArtifactValue::Directory { manifest }))
        }
        ActionKind::FilteredDir {
            src_dir,
            subdir,
            include,
            exclude,
            output_idx,
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let src_manifest = require_dir_input(inputs, src_dir)?;
            let manifest = filter_manifest(src_manifest, subdir, include, exclude)?;
            Ok(single_output(output, ArtifactValue::Directory { manifest }))
        }
        ActionKind::MergedDir {
            dirs,
            exclude,
            output_idx,
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let manifest = merge_manifests(dirs, exclude, inputs)?;
            Ok(single_output(output, ArtifactValue::Directory { manifest }))
        }
        ActionKind::DownloadFile {
            urls,
            sha256,
            size_bytes,
            executable,
            output_idx,
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let digest = download_verified(urls, sha256, *size_bytes, exec_root, cache)?;
            Ok(single_output(
                output,
                ArtifactValue::File {
                    digest,
                    executable: *executable,
                },
            ))
        }
        ActionKind::ExtractArchive {
            archive,
            strip_prefix,
            format,
            output_idx,
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let ArtifactValue::File { digest, .. } = require_input(inputs, archive)? else {
                bail!(
                    "ExtractArchive input '{}' is not a file",
                    archive.canonical_rel_path()
                );
            };
            let archive_path = cache
                .local_blob_path(digest)
                .ok_or_else(|| anyhow!("missing archive blob '{}'", digest.sha256))?;
            let manifest = extract_archive_to_manifest(
                &archive_path,
                strip_prefix,
                format.as_deref(),
                exec_root,
                cache,
            )?;
            Ok(single_output(output, ArtifactValue::Directory { manifest }))
        }
        ActionKind::Run { .. } => bail!("ActionKind::Run must be executed via LocalExecutor"),
    }
}

/// Returns true when `path` matches glob `pattern` supporting `*`, `**`, `?`, and dir prefixes.
pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool {
    let norm_pat = pattern.trim_matches('/');
    if let Some(prefix) = pattern.strip_suffix('/') {
        return path == prefix.trim_start_matches('/')
            || path.starts_with(&format!("{}/", prefix.trim_start_matches('/')));
    }
    glob_match_bytes(norm_pat.as_bytes(), path.as_bytes())
}

fn require_output(outputs: &[DeclaredOutput], idx: usize) -> Result<&DeclaredOutput> {
    outputs
        .get(idx)
        .ok_or_else(|| anyhow!("action output index {idx} out of bounds"))
}

fn require_input<'a>(
    inputs: &'a BTreeMap<ArtifactId, ArtifactValue>,
    id: &ArtifactId,
) -> Result<&'a ArtifactValue> {
    inputs
        .get(id)
        .ok_or_else(|| anyhow!("missing action input '{}'", id.canonical_rel_path()))
}

fn require_dir_input<'a>(
    inputs: &'a BTreeMap<ArtifactId, ArtifactValue>,
    id: &ArtifactId,
) -> Result<&'a TreeManifest> {
    match require_input(inputs, id)? {
        ArtifactValue::Directory { manifest } => Ok(manifest),
        ArtifactValue::File { .. } => {
            bail!("expected directory input '{}'", id.canonical_rel_path())
        }
    }
}

fn single_output(output: &DeclaredOutput, value: ArtifactValue) -> BTreeMap<String, ArtifactValue> {
    let mut map = BTreeMap::new();
    map.insert(output.short_path.clone(), value);
    map
}

fn build_dir_manifest(
    entries: &BTreeMap<String, ArtifactId>,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
) -> Result<TreeManifest> {
    let mut out = Vec::new();
    for (name, id) in entries {
        let rel = normalize_rel_path(name)?;
        match require_input(inputs, id)? {
            ArtifactValue::File { digest, executable } => {
                out.push(TreeEntry {
                    rel_path: rel,
                    digest: digest.clone(),
                    executable: *executable,
                    symlink_target: None,
                });
            }
            ArtifactValue::Directory { manifest } => {
                for sub in &manifest.entries {
                    out.push(TreeEntry {
                        rel_path: format!("{rel}/{}", sub.rel_path),
                        digest: sub.digest.clone(),
                        executable: sub.executable,
                        symlink_target: sub.symlink_target.clone(),
                    });
                }
            }
        }
    }
    Ok(TreeManifest::from_entries(out))
}

fn filter_manifest(
    src: &TreeManifest,
    subdir: &str,
    include: &[String],
    exclude: &[String],
) -> Result<TreeManifest> {
    let prefix = if subdir.is_empty() {
        String::new()
    } else {
        format!("{}/", normalize_rel_path(subdir)?)
    };
    let mut out = Vec::new();
    for entry in &src.entries {
        let rel = if prefix.is_empty() {
            entry.rel_path.as_str()
        } else {
            let Some(stripped) = entry.rel_path.strip_prefix(&prefix) else {
                continue;
            };
            stripped
        };
        if !include.is_empty() && !include.iter().any(|pat| glob_matches(pat, rel)) {
            continue;
        }
        if exclude.iter().any(|pat| glob_matches(pat, rel)) {
            continue;
        }
        out.push(TreeEntry {
            rel_path: rel.to_string(),
            ..entry.clone()
        });
    }
    Ok(TreeManifest::from_entries(out))
}

fn merge_manifests(
    dirs: &[ArtifactId],
    exclude: &[String],
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
) -> Result<TreeManifest> {
    let mut merged: BTreeMap<String, TreeEntry> = BTreeMap::new();
    for id in dirs {
        let manifest = require_dir_input(inputs, id)?;
        for entry in &manifest.entries {
            if exclude.iter().any(|pat| glob_matches(pat, &entry.rel_path)) {
                continue;
            }
            merged.insert(entry.rel_path.clone(), entry.clone());
        }
    }
    Ok(TreeManifest::from_entries(merged.into_values().collect()))
}

fn download_verified(
    urls: &[String],
    sha256: &str,
    size_bytes: Option<u64>,
    exec_root: &Path,
    cache: &LayeredCache,
) -> Result<crate::model::Digest> {
    if let Some(hit) = cache.resolve_download(sha256, size_bytes)? {
        return Ok(hit);
    }
    if urls.is_empty() {
        bail!("DownloadFile for '{sha256}' missed cache and has no URLs");
    }
    fs::create_dir_all(exec_root)?;
    let mut last_err = None;
    for url in urls {
        let tmp = NamedTempFile::new_in(exec_root)?;
        let status = Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--retry",
                "3",
                "--retry-delay",
                "2",
                "--output",
            ])
            .arg(tmp.path())
            .arg(url)
            .stdin(Stdio::null())
            .output();
        let output = match status {
            Ok(out) => out,
            Err(err) => {
                last_err = Some(anyhow!("curl {url}: {err}"));
                continue;
            }
        };
        if !output.status.success() {
            last_err = Some(anyhow!(
                "curl {url} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
            continue;
        }
        let (actual_hash, actual_size) = sha256_file(tmp.path())?;
        if actual_hash != sha256 {
            last_err = Some(anyhow!(
                "sha256 mismatch for {url}: expected {sha256}, got {actual_hash}"
            ));
            continue;
        }
        if let Some(expected_size) = size_bytes
            && actual_size != expected_size
        {
            last_err = Some(anyhow!(
                "size mismatch for {url}: expected {expected_size}, got {actual_size}"
            ));
            continue;
        }
        let digest = cache.put_file(tmp.path())?;
        cache.save_download_cache(sha256, tmp.path())?;
        return Ok(digest);
    }
    Err(last_err.unwrap_or_else(|| anyhow!("failed to download '{sha256}'")))
}

fn extract_archive_to_manifest(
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
            let reader = GzDecoder::new(File::open(archive_path)?);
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

enum ArchiveFormat {
    TarGz,
    Zip,
    TarXz,
    TarZst,
}

fn detect_archive_format(path: &Path, hint: Option<&str>) -> Result<ArchiveFormat> {
    let mut header = [0u8; 6];
    let mut file = File::open(path)?;
    let count = file.read(&mut header)?;
    let slice = &header[..count];
    if slice.starts_with(&GZIP_MAGIC) {
        return Ok(ArchiveFormat::TarGz);
    }
    if slice.starts_with(&ZIP_MAGIC) {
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
    let mut child = Command::new(tool)
        .args(["-dc"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {tool} for {}", archive_path.display()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("{tool} missing stdout pipe"))?;
    let unpack_result = unpack_tar(stdout, dest, strip);
    let output = child.wait_with_output()?;
    unpack_result?;
    if !output.status.success() {
        bail!(
            "{tool} decompression failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn unpack_tar<R: Read>(reader: R, dest: &Path, strip: &str) -> Result<()> {
    let mut archive = Archive::new(reader);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.to_string_lossy().replace('\\', "/");
        let Some(rel) = strip_archive_path(&raw_path, strip)? else {
            continue;
        };
        let target_path = dest.join(&rel);
        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);
        if entry_type == EntryType::Directory {
            fs::create_dir_all(&target_path)?;
            continue;
        }
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if entry_type == EntryType::Symlink {
            let link_name = entry
                .link_name()?
                .ok_or_else(|| anyhow!("tar symlink '{rel}' missing target"))?;
            let link_str = link_name.to_string_lossy().to_string();
            validate_tree_symlink(&rel, &link_str)?;
            create_symlink(&link_str, &target_path)?;
            continue;
        }
        if entry_type == EntryType::Regular || entry_type == EntryType::Continuous {
            let mut out = File::create(&target_path)?;
            io::copy(&mut entry, &mut out)?;
            set_mode(&target_path, (mode & 0o111) != 0)?;
        }
    }
    Ok(())
}

fn extract_zip(archive_path: &Path, dest: &Path, strip: &str) -> Result<()> {
    let mut file = File::open(archive_path)?;
    let len = file.metadata()?.len();
    let tail_len = len.min(65_557) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;
    let eocd_pos = find_eocd(&tail).ok_or_else(|| anyhow!("zip EOCD record not found"))?;
    let total_entries = read_u16(&tail, eocd_pos + 10)? as usize;
    let cd_offset = read_u32(&tail, eocd_pos + 16)? as u64;
    let cd_size = read_u32(&tail, eocd_pos + 12)? as usize;
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd)?;
    let mut cursor = 0usize;
    for _ in 0..total_entries {
        if read_u32(&cd, cursor)? != ZIP_CD_SIG {
            bail!("invalid zip central directory signature");
        }
        let method = read_u16(&cd, cursor + 10)?;
        let comp_size = read_u32(&cd, cursor + 20)? as u64;
        let name_len = read_u16(&cd, cursor + 28)? as usize;
        let extra_len = read_u16(&cd, cursor + 30)? as usize;
        let comment_len = read_u16(&cd, cursor + 32)? as usize;
        let ext_attr = read_u32(&cd, cursor + 38)?;
        let local_offset = read_u32(&cd, cursor + 42)? as u64;
        let raw_name = std::str::from_utf8(&cd[cursor + 46..cursor + 46 + name_len])
            .context("non-UTF-8 zip entry name")?;
        cursor += 46 + name_len + extra_len + comment_len;
        let unix_mode = (ext_attr >> 16) as u16;
        let is_dir = raw_name.ends_with('/') || (unix_mode & 0o170000) == 0o040000;
        let Some(rel) = strip_archive_path(raw_name, strip)? else {
            continue;
        };
        let target_path = dest.join(&rel);
        if is_dir {
            fs::create_dir_all(&target_path)?;
            continue;
        }
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = read_zip_entry_payload(&mut file, local_offset, comp_size, method)?;
        if (unix_mode & 0o170000) == 0o120000 {
            let link_target = String::from_utf8(payload).context("non-UTF-8 zip symlink target")?;
            validate_tree_symlink(&rel, &link_target)?;
            create_symlink(&link_target, &target_path)?;
            continue;
        }
        fs::write(&target_path, &payload)?;
        set_mode(&target_path, (unix_mode & 0o111) != 0)?;
    }
    Ok(())
}

fn read_zip_entry_payload(
    file: &mut File,
    local_offset: u64,
    comp_size: u64,
    method: u16,
) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(local_offset))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    if read_u32(&header, 0)? != ZIP_LFH_SIG {
        bail!("invalid zip local file header signature");
    }
    let name_len = read_u16(&header, 26)? as u64;
    let extra_len = read_u16(&header, 28)? as u64;
    file.seek(SeekFrom::Start(local_offset + 30 + name_len + extra_len))?;
    let mut compressed = vec![0u8; comp_size as usize];
    file.read_exact(&mut compressed)?;
    match method {
        ZIP_METHOD_STORE => Ok(compressed),
        ZIP_METHOD_DEFLATE => {
            let mut decoder = DeflateDecoder::new(&compressed[..]);
            let mut out = Vec::new();
            decoder.read_to_end(&mut out)?;
            Ok(out)
        }
        other => bail!("unsupported zip compression method {other}"),
    }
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
    let slice: [u8; 2] = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| anyhow!("truncated zip u16 field"))?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow!("truncated zip u32 field"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

fn glob_match_bytes(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    let mut star_crosses = false;
    while ti < text.len() {
        if pi + 1 < pat.len() && pat[pi] == b'*' && pat[pi + 1] == b'*' {
            pi += 2;
            if pi < pat.len() && pat[pi] == b'/' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
            star_crosses = true;
            continue;
        }
        if pi < pat.len() && pat[pi] == b'*' {
            pi += 1;
            star_pi = Some(pi);
            star_ti = ti;
            star_crosses = false;
            continue;
        }
        if pi < pat.len() && (pat[pi] == text[ti] || (pat[pi] == b'?' && text[ti] != b'/')) {
            pi += 1;
            ti += 1;
            continue;
        }
        if let Some(saved_pi) = star_pi
            && (star_crosses || text[star_ti] != b'/')
        {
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

#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &str, dest: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    symlink(target, dest).with_context(|| format!("symlink {} -> {target}", dest.display()))
}

#[cfg(not(unix))]
fn create_symlink(_target: &str, dest: &Path) -> Result<()> {
    bail!(
        "symlinks are unsupported on this platform: {}",
        dest.display()
    )
}
