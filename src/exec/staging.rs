use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::cache::CasStore;
use crate::cache::LayeredCache;
use crate::cache::local::file_matches;
use crate::cache::local::validate_tree_symlink;
use crate::fs_util::copy_dir_recursive;
use crate::fs_util::is_executable;
use crate::fs_util::remove_if_exists;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::BuiltOutput;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::Stats;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

/// Stages all action inputs into `exec_root` using unified canonical relative paths.
/// Directories are symlinked to immutable `TreeCache` entries to preserve relative runtime paths.
pub fn stage_inputs(
    exec_root: &Path,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    cache: &LayeredCache,
) -> Result<()> {
    for (id, value) in inputs {
        let rel = normalize_rel_path(&id.canonical_rel_path())?;
        let dest = exec_root.join(&rel);
        match value {
            ArtifactValue::File { digest, executable } => {
                if !cache.get_to_file(digest, &dest, *executable)? {
                    bail!("missing CAS blob '{}' for input '{rel}'", digest.sha256);
                }
            }
            ArtifactValue::Directory { manifest } => {
                let tree_dir = cache.materialize_tree(manifest)?;
                let parent = dest.parent().ok_or_else(|| {
                    anyhow::anyhow!("destination has no parent: {}", dest.display())
                })?;
                fs::create_dir_all(parent)?;
                remove_if_exists(&dest)?;
                create_symlink(&tree_dir, &dest)?;
            }
        }
    }
    Ok(())
}

/// Copies a directory tree into a writable staging location without symlinking immutable storage.
pub fn stage_dir_writable(src: &Path, dest: &Path) -> Result<()> {
    remove_if_exists(dest)?;
    copy_dir_recursive(src, dest)
}

/// Ensures parent directories exist inside `exec_root` for every declared action output.
pub fn prepare_output_dirs(
    exec_root: &Path,
    owner: &ConfiguredLabel,
    action_idx: u32,
    outputs: &[DeclaredOutput],
) -> Result<()> {
    for output in outputs {
        let declared = ArtifactId::Declared {
            owner: owner.clone(),
            action_idx,
            short_path: output.short_path.clone(),
            is_dir: output.is_dir,
        };
        let path = exec_root.join(normalize_rel_path(&declared.canonical_rel_path())?);
        if output.is_dir {
            fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// Captures declared file and directory outputs after action execution into `cache`.
pub fn capture_outputs(
    exec_root: &Path,
    owner: &ConfiguredLabel,
    action_idx: u32,
    outputs: &[DeclaredOutput],
    cache: &LayeredCache,
) -> Result<BTreeMap<String, ArtifactValue>> {
    let exec_canon = exec_root
        .canonicalize()
        .with_context(|| format!("canonicalize exec root {}", exec_root.display()))?;
    let mut captured = BTreeMap::new();
    for output in outputs {
        let norm_short = normalize_rel_path(&output.short_path)?;
        let declared = ArtifactId::Declared {
            owner: owner.clone(),
            action_idx,
            short_path: norm_short.clone(),
            is_dir: output.is_dir,
        };
        let out_path = exec_root.join(normalize_rel_path(&declared.canonical_rel_path())?);
        let value = if output.is_dir {
            ArtifactValue::Directory {
                manifest: capture_directory(&out_path, cache)?,
            }
        } else {
            capture_file(&out_path, &exec_canon, &norm_short, cache)?
        };
        captured.insert(norm_short, value);
    }
    Ok(captured)
}

/// Captures a directory tree into CAS and returns its deterministic sorted `TreeManifest`.
pub fn capture_directory(dir: &Path, cache: &LayeredCache) -> Result<TreeManifest> {
    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("missing output dir {}", dir.display()))?;
    if !meta.is_dir() {
        bail!(
            "declared directory output is not a directory: {}",
            dir.display()
        );
    }
    let mut entries = Vec::new();
    walk_capture_dir(dir, dir, cache, &mut entries)?;
    TreeManifest::from_entries(entries)
}

/// Materializes declared action outputs into `<repo_root>/<canonical_rel_path>`.
/// Refuses to prune any directory redirected outside `repo_root` through an ancestor symlink.
pub fn materialize_outputs(
    repo_root: &Path,
    owner: &ConfiguredLabel,
    action_idx: u32,
    outputs: &BTreeMap<String, ArtifactValue>,
    cache: &LayeredCache,
    stats: &mut Stats,
) -> Result<Vec<BuiltOutput>> {
    let mut built = Vec::with_capacity(outputs.len());
    for (short_path, value) in outputs {
        let norm_short = normalize_rel_path(short_path)?;
        let is_dir = matches!(value, ArtifactValue::Directory { .. });
        let id = ArtifactId::Declared {
            owner: owner.clone(),
            action_idx,
            short_path: norm_short,
            is_dir,
        };
        let rel = normalize_rel_path(&id.canonical_rel_path())?;
        let dest = repo_root.join(&rel);
        check_no_redirected_ancestors(&dest, repo_root)?;
        match value {
            ArtifactValue::File { digest, executable } => {
                if !file_matches(&dest, &digest.sha256, *executable) {
                    if !cache.get_to_file(digest, &dest, *executable)? {
                        bail!("missing CAS blob '{}' for '{rel}'", digest.sha256);
                    }
                    stats.artifacts_materialized += 1;
                }
                built.push(BuiltOutput {
                    label: owner.target.canonical(),
                    path: dest.to_string_lossy().to_string(),
                    sha256: digest.sha256.clone(),
                    size_bytes: digest.size_bytes,
                    executable: *executable,
                    is_dir: false,
                });
            }
            ArtifactValue::Directory { manifest } => {
                materialize_dir_output(&dest, manifest, cache, stats)?;
                built.push(BuiltOutput {
                    label: owner.target.canonical(),
                    path: dest.to_string_lossy().to_string(),
                    sha256: manifest.tree_digest.sha256.clone(),
                    size_bytes: manifest.tree_digest.size_bytes,
                    executable: false,
                    is_dir: true,
                });
            }
        }
    }
    Ok(built)
}

/// Removes files and empty subdirectories under `target_dir` not listed in `expected`.
/// Refuses to enter a symlinked `target_dir`.
pub fn prune_stale_outputs(target_dir: &Path, expected: &BTreeSet<String>) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(target_dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        bail!("output directory is a symlink: {}", target_dir.display());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    let mut stack = vec![target_dir.to_path_buf()];
    let mut visited = Vec::new();
    while let Some(dir) = stack.pop() {
        visited.push(dir.clone());
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() && !file_type.is_symlink() {
                stack.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(target_dir)?
                .to_string_lossy()
                .replace('\\', "/");
            if !expected.contains(&rel) {
                remove_if_exists(&path)?;
            }
        }
    }
    for dir in visited.into_iter().rev() {
        if dir != target_dir && fs::read_dir(&dir)?.next().is_none() {
            fs::remove_dir(&dir)?;
        }
    }
    Ok(())
}

/// Returns the canonical path of a declared output inside `exec_root`.
pub fn declared_output_path(
    exec_root: &Path,
    owner: &ConfiguredLabel,
    action_idx: u32,
    output: &DeclaredOutput,
) -> Result<PathBuf> {
    let declared = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx,
        short_path: output.short_path.clone(),
        is_dir: output.is_dir,
    };
    Ok(exec_root.join(normalize_rel_path(&declared.canonical_rel_path())?))
}

fn capture_file(
    path: &Path,
    exec_canon: &Path,
    label: &str,
    cache: &LayeredCache,
) -> Result<ArtifactValue> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("missing declared output '{label}'"))?;
    if meta.file_type().is_symlink() {
        let resolved = path
            .canonicalize()
            .with_context(|| format!("resolve output symlink '{label}'"))?;
        if !resolved.starts_with(exec_canon) {
            bail!("output symlink '{label}' escapes execution root");
        }
    }
    if !path.is_file() {
        bail!("declared output '{label}' is not a regular file");
    }
    let digest = cache.put_file(path)?;
    let executable = is_executable(&fs::metadata(path)?);
    Ok(ArtifactValue::File { digest, executable })
}

fn walk_capture_dir(
    root: &Path,
    current: &Path,
    cache: &LayeredCache,
    out: &mut Vec<TreeEntry>,
) -> Result<()> {
    for entry in fs::read_dir(current).with_context(|| format!("read dir {}", current.display()))? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)?
            .to_string_lossy()
            .replace('\\', "/");
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?.to_string_lossy().to_string();
            validate_tree_symlink(&rel, &target)?;
            out.push(TreeEntry {
                rel_path: rel,
                digest: Digest {
                    sha256: crate::fs_util::sha256_bytes(target.as_bytes()),
                    size_bytes: target.len() as u64,
                },
                executable: false,
                symlink_target: Some(target),
            });
            continue;
        }
        if meta.is_dir() {
            walk_capture_dir(root, &path, cache, out)?;
            continue;
        }
        if meta.is_file() {
            let digest = cache.put_file(&path)?;
            out.push(TreeEntry {
                rel_path: rel,
                digest,
                executable: is_executable(&meta),
                symlink_target: None,
            });
        }
    }
    Ok(())
}

fn materialize_dir_output(
    dest: &Path,
    manifest: &TreeManifest,
    cache: &LayeredCache,
    stats: &mut Stats,
) -> Result<()> {
    if dest.is_symlink() {
        remove_if_exists(dest)?;
    }
    fs::create_dir_all(dest)?;
    let expected: BTreeSet<String> = manifest
        .entries
        .iter()
        .map(|entry| entry.rel_path.clone())
        .collect();
    prune_stale_outputs(dest, &expected)?;
    for entry in &manifest.entries {
        let rel = normalize_rel_path(&entry.rel_path)?;
        let target_path = dest.join(&rel);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Some(link_target) = &entry.symlink_target {
            validate_tree_symlink(&rel, link_target)?;
            remove_if_exists(&target_path)?;
            create_symlink(Path::new(link_target), &target_path)?;
            stats.artifacts_materialized += 1;
            continue;
        }
        if !file_matches(&target_path, &entry.digest.sha256, entry.executable) {
            if !cache.get_to_file(&entry.digest, &target_path, entry.executable)? {
                bail!(
                    "missing CAS blob '{}' for directory entry '{rel}'",
                    entry.digest.sha256
                );
            }
            stats.artifacts_materialized += 1;
        }
    }
    Ok(())
}

pub fn check_no_redirected_ancestors(target: &Path, stop_at: &Path) -> Result<()> {
    for ancestor in target.ancestors().skip(1).take_while(|p| *p != stop_at) {
        if let Ok(meta) = fs::symlink_metadata(ancestor)
            && meta.file_type().is_symlink()
        {
            bail!(
                "output directory ancestor is a symlink: {}",
                ancestor.display()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, dest: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    symlink(target, dest)
        .with_context(|| format!("symlink {} -> {}", dest.display(), target.display()))
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, dest: &Path) -> Result<()> {
    bail!(
        "symlinks are unsupported on this platform: {}",
        dest.display()
    )
}
