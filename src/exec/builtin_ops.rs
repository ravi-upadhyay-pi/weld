use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tempfile::NamedTempFile;

use crate::cache::CasStore;
use crate::cache::LayeredCache;
use crate::cache::local::validate_manifest_symlinks;
use crate::cache::local::validate_tree_symlink;
use crate::exec::archive::extract_archive_to_manifest;
pub(crate) use crate::exec::glob::glob_matches;
use std::sync::Arc;

use crate::exec::local::render_cmd_string_with_tsets;
use crate::fs_util::lock_exec_spawn;
use crate::fs_util::sha256_file;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::TSetNode;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::WriteContent;
use crate::model::label::normalize_rel_path;

/// Executes any built-in in-process `ActionKind` (everything except `ActionKind::Run`).
pub fn execute_builtin_action(
    owner: &ConfiguredLabel,
    action: &ActionSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    exec_root: &Path,
    cache: &LayeredCache,
    offline: bool,
) -> Result<BTreeMap<String, ArtifactValue>> {
    execute_builtin_action_with_tsets(owner, action, inputs, exec_root, cache, offline, &|_| None)
}

/// Executes any built-in in-process `ActionKind`, lazily expanding `TSetProjection` nodes.
#[allow(clippy::too_many_arguments)]
pub fn execute_builtin_action_with_tsets(
    _owner: &ConfiguredLabel,
    action: &ActionSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    exec_root: &Path,
    cache: &LayeredCache,
    offline: bool,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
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
                WriteContent::CmdArgs(spec) => {
                    render_cmd_string_with_tsets(spec, exec_root, resolve_tset)?
                }
            };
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
            output_idx, value, ..
        } => {
            let output = require_output(&action.outputs, *output_idx)?;
            let digest = cache.put_bytes(value.as_bytes())?;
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
            let is_dir = matches!(value, ArtifactValue::Directory { .. });
            if is_dir != output.is_dir {
                bail!(
                    "CopyFile type mismatch for '{}': expected {}, got {}",
                    output.short_path,
                    if output.is_dir { "directory" } else { "file" },
                    if is_dir { "directory" } else { "file" }
                );
            }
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
            let digest = download_verified(urls, sha256, *size_bytes, exec_root, cache, offline)?;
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
                .ensure_local_blob(digest)?
                .ok_or_else(|| anyhow!("missing archive blob '{}'", digest.sha256))?;
            let manifest =
                extract_archive_to_manifest(&archive_path, strip_prefix, format.as_deref(), cache)?;
            Ok(single_output(output, ArtifactValue::Directory { manifest }))
        }
        ActionKind::Run { .. } => bail!("ActionKind::Run must be executed via LocalExecutor"),
    }
}

fn require_output(outputs: &[DeclaredOutput], idx: u32) -> Result<&DeclaredOutput> {
    outputs
        .get(idx as usize)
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
                for sub in manifest.entries.iter() {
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
    validate_manifest_symlinks(&out)?;
    TreeManifest::from_entries(out)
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
    for entry in src.entries.iter() {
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
        if let Some(target) = &entry.symlink_target {
            validate_tree_symlink(rel, target)?;
        }
        out.push(TreeEntry {
            rel_path: rel.to_string(),
            ..entry.clone()
        });
    }
    validate_manifest_symlinks(&out)?;
    TreeManifest::from_entries(out)
}

fn merge_manifests(
    dirs: &[ArtifactId],
    exclude: &[String],
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
) -> Result<TreeManifest> {
    let mut merged: BTreeMap<String, TreeEntry> = BTreeMap::new();
    for id in dirs {
        let manifest = require_dir_input(inputs, id)?;
        for entry in manifest.entries.iter() {
            if exclude.iter().any(|pat| glob_matches(pat, &entry.rel_path)) {
                continue;
            }
            merged.insert(entry.rel_path.clone(), entry.clone());
        }
    }
    let out: Vec<TreeEntry> = merged.into_values().collect();
    validate_manifest_symlinks(&out)?;
    TreeManifest::from_entries(out)
}

fn download_verified(
    urls: &[String],
    sha256: &str,
    size_bytes: Option<u64>,
    exec_root: &Path,
    cache: &LayeredCache,
    offline: bool,
) -> Result<Digest> {
    if let Some(hit) = cache.resolve_download(sha256, size_bytes)? {
        return Ok(hit);
    }
    if offline {
        bail!("DownloadFile for '{sha256}' missed cache while --offline is set");
    }
    if urls.is_empty() {
        bail!("DownloadFile for '{sha256}' missed cache and has no URLs");
    }
    fs::create_dir_all(exec_root)?;
    let mut last_err = None;
    for url in urls {
        let tmp = NamedTempFile::new_in(exec_root)?;
        let mut cmd = Command::new("curl");
        cmd.args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--connect-timeout",
            "30",
            "--max-time",
            "600",
            "--retry",
            "3",
            "--retry-delay",
            "2",
            "--output",
        ])
        .arg(tmp.path())
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let child = {
            let _spawn_guard = lock_exec_spawn();
            cmd.spawn()
        };
        let output = match child
            .with_context(|| format!("spawn curl for {url}"))
            .and_then(|proc| {
                proc.wait_with_output()
                    .with_context(|| format!("wait curl for {url}"))
            }) {
            Ok(out) => out,
            Err(err) => {
                last_err = Some(err);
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
