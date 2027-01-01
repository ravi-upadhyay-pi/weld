use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tempfile::Builder;
use tempfile::TempDir;

use crate::cache::CasStore;
use crate::cache::LayeredCache;
use crate::fs_util::canonicalize_clean;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::create_symlink;
use crate::fs_util::file_matches;
use crate::fs_util::is_executable;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::lock_exec_write;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_file_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::stage_dir_link;
use crate::fs_util::validate_tree_symlink;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::BuiltOutput;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::Stats;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::canonical_output_prefix;
use crate::model::label::normalize_rel_path;
use crate::model::validate_manifest_symlinks;

/// Isolated execution directory with a staged `root` under `weld-out/exec` and a short
/// private `tmp` directory in the OS temp directory so Unix sockets under `TMPDIR` never
/// overflow `sun_path` on deep repository paths.
pub struct ExecSandbox {
    dir: Option<TempDir>,
    tmp_dir: Option<TempDir>,
    root: PathBuf,
    tmp: PathBuf,
}

impl ExecSandbox {
    /// Creates a new sandbox with non-hidden `root` under `base_dir` and a short private `tmp`.
    pub fn new_in(base_dir: &Path) -> Result<Self> {
        let dir = Builder::new().prefix("run-").tempdir_in(base_dir)?;
        let root = dir.path().join("root");
        fs::create_dir_all(&root)?;
        let (tmp_dir, tmp) = create_short_tmp_dir(dir.path())?;
        Ok(Self {
            dir: Some(dir),
            tmp_dir,
            root,
            tmp,
        })
    }

    /// Returns the staged execution root where inputs and declared outputs live.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the private scratch directory bound to `TMPDIR` and `WELD_SCRATCH_PATH`.
    pub fn tmp_dir(&self) -> &Path {
        &self.tmp
    }
}

impl Drop for ExecSandbox {
    fn drop(&mut self) {
        for slot in [&mut self.tmp_dir, &mut self.dir] {
            if let Some(dir) = slot.take() {
                let path = dir.keep();
                let _ = remove_if_exists(&path);
            }
        }
    }
}

/// Stages all action inputs into `exec_root` using unified canonical relative paths.
/// Directories are symlinked to immutable `TreeCache` entries to preserve relative runtime paths.
pub fn stage_inputs(
    exec_root: &Path,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    cache: &LayeredCache,
) -> Result<()> {
    stage_inputs_with_writable_cwd(exec_root, inputs, cache, None)
}

/// Stages all action inputs into `exec_root`, materializing `writable_cwd` as a writable tree copy
/// so compilers run inside `cwd` can write relative scratch caches without mutating `TreeCache`.
pub fn stage_inputs_with_writable_cwd(
    exec_root: &Path,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    cache: &LayeredCache,
    writable_cwd: Option<&ArtifactId>,
) -> Result<()> {
    let writable_cwd_rel = writable_cwd
        .map(|id| normalize_rel_path(&id.canonical_rel_path()))
        .transpose()?;
    let mut normalized = Vec::with_capacity(inputs.len());
    let mut staged_dirs = BTreeSet::new();
    for (id, value) in inputs {
        let rel = normalize_rel_path(&id.canonical_rel_path())?;
        if matches!(value, ArtifactValue::Directory { .. }) {
            staged_dirs.insert(rel.clone());
        }
        normalized.push((rel, value));
    }
    let mut to_stage = Vec::with_capacity(normalized.len());
    let mut missing_candidates = Vec::new();
    for (rel, value) in normalized {
        let include_self = matches!(value, ArtifactValue::File { .. });
        if has_dir_prefix(&rel, &staged_dirs, include_self) {
            continue;
        }
        value.collect_file_digests(&mut missing_candidates);
        to_stage.push((rel, value));
    }
    cache.prefetch_missing_local(&missing_candidates)?;
    for (rel, value) in to_stage {
        let dest = exec_root.join(&rel);
        match value {
            ArtifactValue::File { digest, executable } => {
                if !cache.get_to_file(digest, &dest, *executable)? {
                    bail!("missing CAS blob '{}' for input '{rel}'", digest.sha256);
                }
            }
            ArtifactValue::Directory { manifest } => {
                let tree_dir = cache.materialize_tree(manifest)?;
                let needs_writable = writable_cwd_rel
                    .as_deref()
                    .is_some_and(|cwd_rel| is_same_or_within(cwd_rel, &rel));
                if needs_writable {
                    stage_dir_writable(&tree_dir, &dest)?;
                } else {
                    ensure_parent_dir(&dest)?;
                    remove_if_exists(&dest)?;
                    stage_dir_link(&tree_dir, &dest)?;
                }
            }
        }
    }
    Ok(())
}

/// Ensures parent directories exist inside `exec_root` for every declared action output.
pub fn prepare_output_dirs(
    exec_root: &Path,
    owner: &ConfiguredLabel,
    outputs: &[DeclaredOutput],
) -> Result<()> {
    let output_root = exec_root.join(canonical_output_prefix(owner));
    for output in outputs {
        let path = output_root.join(normalize_rel_path(&output.short_path)?);
        if output.is_dir {
            fs::create_dir_all(&path)?;
            continue;
        }
        ensure_parent_dir(&path)?;
    }
    Ok(())
}

/// Captures declared file and directory outputs after action execution into `cache`.
pub fn capture_outputs(
    exec_root: &Path,
    owner: &ConfiguredLabel,
    outputs: &[DeclaredOutput],
    cache: &LayeredCache,
) -> Result<BTreeMap<String, ArtifactValue>> {
    let exec_canon = canonicalize_clean(exec_root)
        .with_context(|| format!("canonicalize exec root {}", exec_root.display()))?;
    let output_root = exec_root.join(canonical_output_prefix(owner));
    let mut captured = BTreeMap::new();
    for output in outputs {
        let norm_short = normalize_rel_path(&output.short_path)?;
        let out_path = output_root.join(&norm_short);
        let value = if output.is_dir {
            ArtifactValue::Directory {
                manifest: capture_directory_within(&out_path, &exec_canon, cache)?,
            }
        } else {
            capture_file(&out_path, &exec_canon, &norm_short, cache)?
        };
        captured.insert(norm_short, value);
    }
    Ok(captured)
}

/// Materializes declared action outputs into `<repo_root>/<canonical_rel_path>`.
/// Refuses to prune any directory redirected outside `repo_root` through an ancestor symlink.
pub fn materialize_outputs(
    repo_root: &Path,
    owner: &ConfiguredLabel,
    outputs: &BTreeMap<String, ArtifactValue>,
    cache: &LayeredCache,
    stats: &mut Stats,
) -> Result<Vec<BuiltOutput>> {
    let mut missing_candidates = Vec::new();
    for value in outputs.values() {
        value.collect_file_digests(&mut missing_candidates);
    }
    cache.prefetch_missing_local(&missing_candidates)?;
    let output_root = repo_root.join(canonical_output_prefix(owner));
    let label = owner.target.canonical();
    let mut built = Vec::with_capacity(outputs.len());
    for (short_path, value) in outputs {
        let norm_short = normalize_rel_path(short_path)?;
        let dest = output_root.join(&norm_short);
        check_no_redirected_ancestors(&dest, repo_root)?;
        let (digest, executable, is_dir) = match value {
            ArtifactValue::File { digest, executable } => {
                ensure_file_materialized(cache, digest, &dest, *executable, &norm_short, stats)?;
                (digest, *executable, false)
            }
            ArtifactValue::Directory { manifest } => {
                materialize_dir_output(&dest, manifest, cache, stats)?;
                (&manifest.tree_digest, false, true)
            }
        };
        built.push(BuiltOutput {
            label: label.clone(),
            path: dest.to_string_lossy().to_string(),
            sha256: digest.sha256.clone(),
            size_bytes: digest.size_bytes,
            executable,
            is_dir,
        });
    }
    Ok(built)
}

/// Removes files and empty subdirectories under `target_dir` not covered by `expected_files`
/// or nested inside `expected_dirs`. Refuses to enter a symlinked `target_dir`.
pub fn prune_stale_outputs(
    target_dir: &Path,
    expected_files: &BTreeSet<String>,
    expected_dirs: &BTreeSet<String>,
) -> Result<()> {
    let meta = match fs::symlink_metadata(target_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("stat output dir {}", target_dir.display()));
        }
    };
    if is_symlink_or_reparse(&meta) {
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
            let rel = rel_slash_path(target_dir, &path)?;
            if has_dir_prefix(&rel, expected_dirs, true) {
                continue;
            }
            let entry_meta = fs::symlink_metadata(&path)?;
            if entry_meta.is_dir() && !is_symlink_or_reparse(&entry_meta) {
                stack.push(path);
                continue;
            }
            if !expected_files.contains(&rel) {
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

/// Rejects any symlink component strictly between `target` and `stop_at`.
pub fn check_no_redirected_ancestors(target: &Path, stop_at: &Path) -> Result<()> {
    let rel = target.strip_prefix(stop_at).map_err(|_| {
        anyhow!(
            "output path '{}' is outside root '{}'",
            target.display(),
            stop_at.display()
        )
    })?;
    let mut cursor = stop_at.to_path_buf();
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    for comp in parent.components() {
        cursor.push(comp);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if is_symlink_or_reparse(&meta) => {
                bail!(
                    "output directory ancestor is a symlink: {}",
                    cursor.display()
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(err).with_context(|| format!("stat ancestor {}", cursor.display()));
            }
        }
    }
    Ok(())
}

pub(crate) fn has_dir_prefix(rel: &str, dirs: &BTreeSet<String>, include_self: bool) -> bool {
    if include_self && dirs.contains(rel) {
        return true;
    }
    let mut cursor = rel;
    while let Some((parent, _)) = cursor.rsplit_once('/') {
        if dirs.contains(parent) {
            return true;
        }
        cursor = parent;
    }
    false
}

fn create_short_tmp_dir(fallback_parent: &Path) -> Result<(Option<TempDir>, PathBuf)> {
    #[cfg(unix)]
    if let Ok(tmp) = Builder::new().prefix("w-").tempdir_in("/tmp") {
        let path = tmp.path().to_path_buf();
        return Ok((Some(tmp), path));
    }
    if let Ok(tmp) = Builder::new().prefix("w-").tempdir() {
        let path = tmp.path().to_path_buf();
        return Ok((Some(tmp), path));
    }
    let path = fallback_parent.join("tmp");
    fs::create_dir_all(&path)?;
    Ok((None, path))
}

fn stage_dir_writable(src: &Path, dest: &Path) -> Result<()> {
    remove_if_exists(dest)?;
    let mut symlinks = Vec::new();
    copy_tree_writable(src, src, dest, &mut symlinks)?;
    for (target_path, link_target) in symlinks {
        create_symlink(&link_target, &target_path)?;
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn ensure_file_materialized(
    cache: &LayeredCache,
    digest: &Digest,
    dest: &Path,
    executable: bool,
    label: &str,
    stats: &mut Stats,
) -> Result<()> {
    if output_matches_digest(cache, digest, dest, executable) {
        return Ok(());
    }
    if !cache.get_to_file(digest, dest, executable)? {
        bail!("missing CAS blob '{}' for '{label}'", digest.sha256);
    }
    stats.artifacts_materialized += 1;
    Ok(())
}

fn is_same_or_within(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn rel_slash_path(root: &Path, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(root)?.to_str().ok_or_else(|| {
        anyhow!(
            "non-UTF-8 path under {}: {}",
            root.display(),
            path.display()
        )
    })?;
    Ok(rel.replace('\\', "/"))
}

fn read_link_utf8(path: &Path) -> Result<String> {
    let raw = fs::read_link(path)?
        .to_str()
        .map(ToString::to_string)
        .ok_or_else(|| anyhow!("non-UTF-8 symlink target at {}", path.display()))?;
    #[cfg(windows)]
    return Ok(raw.replace('\\', "/"));
    #[cfg(not(windows))]
    Ok(raw)
}

fn capture_directory_within(
    dir: &Path,
    root_canon: &Path,
    cache: &LayeredCache,
) -> Result<TreeManifest> {
    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("missing output dir {}", dir.display()))?;
    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
        bail!(
            "declared directory output is not a directory: {}",
            dir.display()
        );
    }
    let dir_canon = canonicalize_clean(dir)
        .with_context(|| format!("canonicalize output dir {}", dir.display()))?;
    if !dir_canon.starts_with(root_canon) {
        bail!(
            "output directory '{}' escapes execution root",
            dir.display()
        );
    }
    let mut entries = Vec::new();
    walk_capture_dir(&dir_canon, &dir_canon, cache, &mut entries)?;
    validate_manifest_symlinks(&entries)?;
    TreeManifest::from_entries(entries)
}

fn capture_file(
    path: &Path,
    exec_canon: &Path,
    label: &str,
    cache: &LayeredCache,
) -> Result<ArtifactValue> {
    fs::symlink_metadata(path).with_context(|| format!("missing declared output '{label}'"))?;
    let resolved =
        canonicalize_clean(path).with_context(|| format!("resolve output path '{label}'"))?;
    if !resolved.starts_with(exec_canon) {
        bail!("output '{label}' escapes execution root");
    }
    let target_meta =
        fs::metadata(&resolved).with_context(|| format!("stat resolved output '{label}'"))?;
    if !target_meta.is_file() {
        bail!("declared output '{label}' is not a regular file");
    }
    let executable = is_executable(&target_meta);
    let digest = cache.local().put_file_with_mode(&resolved, executable)?;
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
        let rel = rel_slash_path(root, &path)?;
        let meta = fs::symlink_metadata(&path)?;
        if is_symlink_or_reparse(&meta) {
            let target = read_link_utf8(&path)?;
            validate_tree_symlink(&rel, &target)?;
            out.push(TreeEntry {
                rel_path: rel,
                digest: Digest {
                    sha256: sha256_bytes(target.as_bytes()),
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
            // `root` is already canonical within `exec_canon` and symlinks are filtered above.
            let executable = is_executable(&meta);
            let digest = cache.local().put_file_with_mode(&path, executable)?;
            out.push(TreeEntry {
                rel_path: rel,
                digest,
                executable,
                symlink_target: None,
            });
            continue;
        }
        bail!("unsupported entry in output directory: {}", path.display());
    }
    Ok(())
}

fn materialize_dir_output(
    dest: &Path,
    manifest: &TreeManifest,
    cache: &LayeredCache,
    stats: &mut Stats,
) -> Result<()> {
    validate_manifest_symlinks(&manifest.entries)?;
    let mut expected = BTreeSet::new();
    let mut normalized = Vec::with_capacity(manifest.entries.len());
    for entry in manifest.entries.iter() {
        let rel = normalize_rel_path(&entry.rel_path)?;
        if !expected.insert(rel.clone()) {
            bail!("duplicate entry '{rel}' in directory output manifest");
        }
        normalized.push((rel, entry));
    }
    if fs::symlink_metadata(dest).is_ok_and(|meta| is_symlink_or_reparse(&meta) || !meta.is_dir()) {
        remove_if_exists(dest)?;
    }
    fs::create_dir_all(dest)?;
    prune_stale_outputs(dest, &expected, &BTreeSet::new())?;
    let mut symlinks = Vec::new();
    for (rel, entry) in normalized {
        if let Some(link_target) = &entry.symlink_target {
            symlinks.push((rel, link_target.as_str()));
            continue;
        }
        let target_path = resolve_output_entry_path(dest, &rel)?;
        ensure_file_materialized(
            cache,
            &entry.digest,
            &target_path,
            entry.executable,
            &rel,
            stats,
        )?;
    }
    for (rel, link_target) in symlinks {
        let target_path = resolve_output_entry_path(dest, &rel)?;
        let already_matches = fs::symlink_metadata(&target_path)
            .is_ok_and(|meta| is_symlink_or_reparse(&meta))
            && fs::read_link(&target_path).is_ok_and(|existing| existing == Path::new(link_target));
        if already_matches {
            continue;
        }
        ensure_parent_dir(&target_path)?;
        remove_if_exists(&target_path)?;
        create_symlink(link_target, &target_path)?;
        stats.artifacts_materialized += 1;
    }
    Ok(())
}

fn resolve_output_entry_path(dest: &Path, rel: &str) -> Result<PathBuf> {
    if let Some((ancestor_rel, file_name)) = rel.rsplit_once('/') {
        return Ok(check_no_symlinks(dest, ancestor_rel)?.join(file_name));
    }
    Ok(dest.join(rel))
}

fn output_matches_digest(
    cache: &LayeredCache,
    digest: &Digest,
    dest: &Path,
    executable: bool,
) -> bool {
    cache.is_materialized_from_cas(digest, dest, executable)
        || file_matches(dest, &digest.sha256, executable)
}

fn copy_tree_writable(
    root: &Path,
    src: &Path,
    dest: &Path,
    symlinks: &mut Vec<(PathBuf, String)>,
) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("create dir {}", dest.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read dir {}", src.display()))? {
        let entry = entry?;
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path)?;
        let target_path = dest.join(entry.file_name());
        if is_symlink_or_reparse(&meta) {
            let rel = rel_slash_path(root, &entry_path)?;
            let link_target = read_link_utf8(&entry_path)?;
            validate_tree_symlink(&rel, &link_target)?;
            symlinks.push((target_path, link_target));
            continue;
        }
        if meta.is_dir() {
            copy_tree_writable(root, &entry_path, &target_path, symlinks)?;
            continue;
        }
        if meta.is_file() {
            let executable = is_executable(&meta);
            let _exec_guard = executable.then(lock_exec_write);
            let mut reader = File::open(&entry_path)?;
            let mut writer = File::create(&target_path)?;
            io::copy(&mut reader, &mut writer)?;
            drop(writer);
            set_file_mode(&target_path, executable)?;
            continue;
        }
        bail!("unsupported entry in tree copy: {}", entry_path.display());
    }
    Ok(())
}
