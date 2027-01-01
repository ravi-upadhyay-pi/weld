use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use tempfile::Builder;

use crate::cache::local::LocalCache;
use crate::exec::staging::has_dir_prefix;
use crate::fs_util::atomic_write_bytes;
use crate::fs_util::atomic_write_from;
use crate::fs_util::canonicalize_clean;
use crate::fs_util::create_symlink;
use crate::fs_util::non_empty_env_os;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_file_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::user_data_base_dir;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CmdArgsSpec;
use crate::model::Digest;
use crate::model::TSetNode;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;
use crate::model::validate_manifest_symlinks;

pub use crate::model::InstallKind;
pub use crate::model::InstallSource;
pub use crate::model::InstalledTool;

const INSTALL_MANIFEST_VERSION: u32 = 1;
const MANIFEST_FILE: &str = "manifest.json";
const LOCK_FILE: &str = ".lock";
const BUNDLES_DIR: &str = "bundles";
const MAX_INSTALL_NAME_LEN: usize = 128;
const BUNDLE_DIGEST_PREFIX_LEN: usize = 12;
const SENTINEL_BUNDLE_ROOT: &str = "__WELD_INSTALL_ROOT__";

/// Persisted manifest tracking all tools installed under an install root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallManifest {
    pub version: u32,
    #[serde(default)]
    pub installs: BTreeMap<String, InstalledTool>,
}

impl Default for InstallManifest {
    fn default() -> Self {
        Self {
            version: INSTALL_MANIFEST_VERSION,
            installs: BTreeMap::new(),
        }
    }
}

/// Resolved install payload classified as either a standalone executable or a self-contained bundle.
#[derive(Debug, Clone)]
pub enum PreparedInstall {
    File {
        rel_path: String,
        digest: Digest,
        executable: bool,
    },
    Bundle {
        cmd_spec: CmdArgsSpec,
        artifacts: BTreeMap<ArtifactId, ArtifactValue>,
    },
}

/// Caller metadata for committing a single tool installation.
#[derive(Debug, Clone)]
pub struct InstallRequest<'a> {
    pub install_root: &'a Path,
    pub name: &'a str,
    pub target: &'a str,
    pub source: InstallSource,
    pub bin_dir: &'a Path,
    pub force: bool,
}

/// Resolves the root directory holding `manifest.json`, `.lock`, and immutable bundles.
pub fn install_root_dir() -> Result<PathBuf> {
    install_root_dir_from(&|name| non_empty_env_os(name))
}

/// Resolves the destination bin directory with precedence CLI `--bin-dir` > config `install(bin_dir)` > platform default.
pub fn resolve_bin_dir(
    cli_bin_dir: Option<&Path>,
    config_bin_dir: Option<&str>,
) -> Result<PathBuf> {
    resolve_bin_dir_from(cli_bin_dir, config_bin_dir, &|name| non_empty_env_os(name))
}

/// Validates an installed executable name against path separators, reserved characters, traversal, whitespace, and leading flags.
pub fn validate_install_name(name: &str) -> Result<()> {
    let invalid = name.is_empty()
        || name.chars().count() > MAX_INSTALL_NAME_LEN
        || name.contains("..")
        || name.starts_with('.')
        || name.starts_with('-')
        || name.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        });
    if invalid {
        bail!(
            "invalid install name '{name}': must be 1-{MAX_INSTALL_NAME_LEN} chars with no path separators, reserved characters (<>:\"/\\|?*), control chars, '..', whitespace, or leading '.'/'-'"
        );
    }
    Ok(())
}

/// Returns true when `dir` matches an entry in the current process's `PATH` after normalization.
pub fn is_dir_on_path(dir: &Path) -> bool {
    let Some(raw_path) = env::var_os("PATH") else {
        return false;
    };
    is_dir_on_path_value(dir, &raw_path)
}

/// Atomically installs a prepared tool binary or bundle under the exclusive install root lock.
/// Returns the recorded `InstalledTool` and `true` when replacing a previously installed entry.
pub fn commit_install(
    req: &InstallRequest<'_>,
    prepared: PreparedInstall,
    cache: &LocalCache,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<(InstalledTool, bool)> {
    validate_install_name(req.name)?;
    let install_root = absolutize_path(req.install_root.to_path_buf())?;
    let bin_dir = absolutize_path(req.bin_dir.to_path_buf())?;
    let _lock = lock_install_root(&install_root)?;
    let mut manifest = load_manifest(&install_root)?;
    let bin_path = bin_dir.join(target_bin_file_name(req.name, &prepared));
    check_install_destination(&manifest, req, &bin_path)?;
    let previous = manifest.installs.get(req.name).cloned();
    let (kind, bundle_dir, digest) = match prepared {
        PreparedInstall::File {
            digest, executable, ..
        } => {
            install_single_file(&bin_path, &digest, executable, cache)?;
            (InstallKind::File, None, digest.sha256)
        }
        PreparedInstall::Bundle {
            cmd_spec,
            artifacts,
        } => {
            let (dir, digest) = install_bundle(
                &install_root,
                req.name,
                &bin_path,
                &cmd_spec,
                &artifacts,
                cache,
                resolve_tset,
            )?;
            (InstallKind::Bundle, Some(dir), digest)
        }
    };
    let tool = InstalledTool {
        name: req.name.to_string(),
        kind,
        bin_path: bin_path.clone(),
        bundle_dir: bundle_dir.clone(),
        target: req.target.to_string(),
        source: req.source.clone(),
        digest,
        installed_at_unix_secs: unix_timestamp_secs(),
    };
    manifest.installs.insert(req.name.to_string(), tool.clone());
    save_manifest(&install_root, &manifest)?;
    if let Some(old) = previous.as_ref() {
        cleanup_replaced_install(old, &bin_path, bundle_dir.as_deref())?;
    }
    Ok((tool, previous.is_some()))
}

/// Returns all tools recorded in `manifest.json`, ordered by install name.
pub fn list_installs(install_root: &Path) -> Result<Vec<InstalledTool>> {
    Ok(load_manifest(install_root)?
        .installs
        .into_values()
        .collect())
}

/// Removes an installed tool binary/launcher, its bundle directory if present, and its manifest record.
pub fn uninstall_tool(install_root: &Path, name: &str) -> Result<InstalledTool> {
    validate_install_name(name)?;
    let _lock = lock_install_root(install_root)?;
    let mut manifest = load_manifest(install_root)?;
    let Some(removed) = manifest.installs.remove(name) else {
        bail!("tool '{name}' is not installed");
    };
    remove_if_exists(&removed.bin_path)?;
    if let Some(bundle_dir) = &removed.bundle_dir {
        remove_bundle_and_empty_parent(bundle_dir)?;
    }
    save_manifest(install_root, &manifest)?;
    Ok(removed)
}

fn install_root_dir_from(env_lookup: &impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(explicit) = env_lookup("WELD_INSTALL_DIR").filter(|val| !val.is_empty()) {
        return absolutize_path(PathBuf::from(explicit));
    }
    user_data_base_dir()
        .map(|base| base.join("installs"))
        .ok_or_else(|| anyhow!("cannot determine install directory: set WELD_INSTALL_DIR or HOME"))
}

fn resolve_bin_dir_from(
    cli_bin_dir: Option<&Path>,
    config_bin_dir: Option<&str>,
    env_lookup: &impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    let raw = if let Some(cli_dir) = cli_bin_dir {
        if cli_dir.as_os_str().is_empty() {
            bail!("--bin-dir must not be empty");
        }
        cli_dir.to_path_buf()
    } else if let Some(cfg_dir) = config_bin_dir {
        if cfg_dir.trim().is_empty() {
            bail!("install(bin_dir = ...) must not be empty");
        }
        expand_tilde_from(cfg_dir, env_lookup)?
    } else {
        default_bin_dir_from(env_lookup)?
    };
    absolutize_path(raw)
}

fn is_dir_on_path_value(dir: &Path, raw_path: &OsString) -> bool {
    let target = normalized_abs_path(dir);
    env::split_paths(raw_path)
        .filter(|entry| !entry.as_os_str().is_empty())
        .any(|entry| normalized_abs_path(&entry) == target)
}

fn absolutize_path(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path);
    }
    Ok(env::current_dir()?.join(path))
}

fn install_single_file(
    bin_path: &Path,
    digest: &Digest,
    executable: bool,
    cache: &LocalCache,
) -> Result<()> {
    let blob_path = verified_local_blob_path(cache, digest, "executable")?;
    let install_exec = if cfg!(unix) { true } else { executable };
    atomic_write_from(bin_path, install_exec, |tmp| copy_file_to(&blob_path, tmp))
}

fn install_bundle(
    install_root: &Path,
    name: &str,
    bin_path: &Path,
    cmd_spec: &CmdArgsSpec,
    artifacts: &BTreeMap<ArtifactId, ArtifactValue>,
    cache: &LocalCache,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<(PathBuf, String)> {
    let digest = compute_bundle_digest(cmd_spec, artifacts, resolve_tset)?;
    let bundle_dir = install_root
        .join(BUNDLES_DIR)
        .join(name)
        .join(&digest[..BUNDLE_DIGEST_PREFIX_LEN]);
    if !bundle_dir.is_dir() {
        stage_bundle_atomic(&bundle_dir, artifacts, cache)?;
    }
    let argv = cmd_spec
        .with_absolute()
        .render_args(Some(&bundle_dir), resolve_tset)?;
    let launcher = format_launcher(&argv)?;
    atomic_write_bytes(bin_path, launcher.as_bytes(), true)?;
    Ok((bundle_dir, digest))
}

fn compute_bundle_digest(
    cmd_spec: &CmdArgsSpec,
    artifacts: &BTreeMap<ArtifactId, ArtifactValue>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<String> {
    let sentinel_argv = cmd_spec
        .with_absolute()
        .render_args(Some(Path::new(SENTINEL_BUNDLE_ROOT)), resolve_tset)?;
    let mut sorted_artifacts = BTreeMap::new();
    for (id, value) in artifacts {
        sorted_artifacts.insert(
            normalize_rel_path(&id.canonical_rel_path())?,
            value.digest_summary(),
        );
    }
    let encoded = serde_json::to_vec(&json!({
        "argv": sentinel_argv,
        "artifacts": sorted_artifacts,
    }))
    .context("serialize bundle digest input")?;
    Ok(sha256_bytes(&encoded))
}

fn stage_bundle_atomic(
    bundle_dir: &Path,
    artifacts: &BTreeMap<ArtifactId, ArtifactValue>,
    cache: &LocalCache,
) -> Result<()> {
    let parent = bundle_dir
        .parent()
        .ok_or_else(|| anyhow!("bundle path '{}' has no parent", bundle_dir.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    let tmp = Builder::new()
        .prefix(".tmp-")
        .tempdir_in(parent)
        .with_context(|| format!("create temp dir in {}", parent.display()))?;
    stage_bundle_artifacts(tmp.path(), artifacts, cache)?;
    let staged = tmp.keep();
    if let Err(err) = fs::rename(&staged, bundle_dir) {
        let _ = remove_if_exists(&staged);
        if bundle_dir.is_dir() {
            return Ok(());
        }
        return Err(err).with_context(|| {
            format!(
                "install bundle {} -> {}",
                staged.display(),
                bundle_dir.display()
            )
        });
    }
    Ok(())
}

fn stage_bundle_artifacts(
    stage_root: &Path,
    artifacts: &BTreeMap<ArtifactId, ArtifactValue>,
    cache: &LocalCache,
) -> Result<()> {
    let mut normalized = Vec::with_capacity(artifacts.len());
    let mut dir_prefixes = BTreeSet::new();
    for (id, value) in artifacts {
        let rel = normalize_rel_path(&id.canonical_rel_path())?;
        if matches!(value, ArtifactValue::Directory { .. }) {
            dir_prefixes.insert(rel.clone());
        }
        normalized.push((rel, value));
    }
    for (rel, value) in normalized {
        if has_dir_prefix(
            &rel,
            &dir_prefixes,
            matches!(value, ArtifactValue::File { .. }),
        ) {
            continue;
        }
        let dest = stage_root.join(&rel);
        match value {
            ArtifactValue::File { digest, executable } => {
                let blob_path = verified_local_blob_path(cache, digest, &rel)?;
                stream_copy_file(&blob_path, &dest, *executable)?;
            }
            ArtifactValue::Directory { manifest } => {
                stage_bundle_directory(&dest, manifest, cache)?;
            }
        }
    }
    Ok(())
}

fn stage_bundle_directory(dest: &Path, manifest: &TreeManifest, cache: &LocalCache) -> Result<()> {
    validate_manifest_symlinks(&manifest.entries)?;
    fs::create_dir_all(dest).with_context(|| format!("create dir {}", dest.display()))?;
    let mut seen = BTreeSet::new();
    let mut symlinks = Vec::new();
    for entry in manifest.entries.iter() {
        let rel = normalize_rel_path(&entry.rel_path)?;
        if !seen.insert(rel.clone()) {
            bail!("duplicate entry '{rel}' in bundle directory manifest");
        }
        if let Some(link_target) = &entry.symlink_target {
            symlinks.push((rel, link_target.as_str()));
            continue;
        }
        let blob_path = verified_local_blob_path(cache, &entry.digest, &rel)?;
        stream_copy_file(&blob_path, &dest.join(&rel), entry.executable)?;
    }
    for (rel, link_target) in symlinks {
        let target_path = dest.join(&rel);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create dir {}", parent.display()))?;
        }
        remove_if_exists(&target_path)?;
        create_symlink(link_target, &target_path)?;
    }
    Ok(())
}

fn verified_local_blob_path(cache: &LocalCache, digest: &Digest, rel: &str) -> Result<PathBuf> {
    let Some((blob_path, meta)) = cache.verified_blob_with_meta(&digest.sha256)? else {
        bail!("missing CAS blob '{}' for '{rel}'", digest.sha256);
    };
    if meta.len() != digest.size_bytes {
        bail!(
            "CAS blob size mismatch for '{rel}': expected {}, got {}",
            digest.size_bytes,
            meta.len()
        );
    }
    Ok(blob_path)
}

fn stream_copy_file(src: &Path, dest: &Path, executable: bool) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
    }
    let mut writer = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    copy_file_to(src, &mut writer)?;
    drop(writer);
    set_file_mode(dest, executable)
}

fn copy_file_to(src: &Path, writer: &mut impl io::Write) -> Result<()> {
    let mut reader = File::open(src).with_context(|| format!("open {}", src.display()))?;
    io::copy(&mut reader, writer).with_context(|| format!("copy {}", src.display()))?;
    Ok(())
}

fn format_launcher(argv: &[String]) -> Result<String> {
    #[cfg(windows)]
    {
        format_windows_launcher(argv)
    }
    #[cfg(not(windows))]
    {
        format_unix_launcher(argv)
    }
}

fn format_unix_launcher(argv: &[String]) -> Result<String> {
    if argv.is_empty() {
        bail!("cannot write launcher for empty command");
    }
    let mut quoted = Vec::with_capacity(argv.len());
    for arg in argv {
        if arg.contains('\0') {
            bail!("launcher argument contains NUL byte");
        }
        quoted.push(format!("'{}'", arg.replace('\'', "'\\''")));
    }
    Ok(format!(
        "#!/bin/sh
exec {} \"$@\"
",
        quoted.join(" ")
    ))
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn format_windows_launcher(argv: &[String]) -> Result<String> {
    if argv.is_empty() {
        bail!("cannot write launcher for empty command");
    }
    let mut quoted = Vec::with_capacity(argv.len());
    for arg in argv {
        if arg.contains(['\r', '\n', '\0', '"']) {
            bail!("Windows launcher argument contains unsupported control or quote character");
        }
        quoted.push(format!("\"{}\"", arg.replace('%', "%%")));
    }
    Ok(format!("@echo off\r\n{} %*\r\n", quoted.join(" ")))
}

fn target_bin_file_name(name: &str, prepared: &PreparedInstall) -> String {
    match prepared {
        PreparedInstall::File { rel_path, .. } => {
            if cfg!(windows)
                && rel_path.to_ascii_lowercase().ends_with(".exe")
                && !name.to_ascii_lowercase().ends_with(".exe")
            {
                format!("{name}.exe")
            } else {
                name.to_string()
            }
        }
        PreparedInstall::Bundle { .. } => {
            if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".cmd") {
                format!("{name}.cmd")
            } else {
                name.to_string()
            }
        }
    }
}

fn check_install_destination(
    manifest: &InstallManifest,
    req: &InstallRequest<'_>,
    bin_path: &Path,
) -> Result<()> {
    if fs::symlink_metadata(bin_path).is_ok_and(|meta| meta.is_dir())
        || fs::metadata(bin_path).is_ok_and(|meta| meta.is_dir())
    {
        bail!(
            "install destination '{}' is an existing directory",
            bin_path.display()
        );
    }
    if let Some(existing) = manifest.installs.get(req.name) {
        let same_dir = existing
            .bin_path
            .parent()
            .zip(bin_path.parent())
            .is_some_and(|(a, b)| same_path_normalized(a, b));
        let same_binding =
            existing.source == req.source && existing.target == req.target && same_dir;
        if !same_binding && !req.force {
            bail!(
                "tool '{}' is already installed from a different source, target, or path ({}); pass --force to replace it",
                req.name,
                existing.bin_path.display()
            );
        }
        if same_dir && same_file_name(&existing.bin_path, bin_path) {
            return Ok(());
        }
    }
    if fs::symlink_metadata(bin_path).is_ok() && !req.force {
        bail!(
            "unmanaged file already exists at '{}'; pass --force to replace it",
            bin_path.display()
        );
    }
    Ok(())
}

fn same_file_name(left: &Path, right: &Path) -> bool {
    match (left.file_name(), right.file_name()) {
        (Some(a), Some(b)) => {
            #[cfg(windows)]
            {
                a.to_string_lossy()
                    .eq_ignore_ascii_case(&b.to_string_lossy())
            }
            #[cfg(not(windows))]
            {
                a == b
            }
        }
        _ => false,
    }
}

fn cleanup_replaced_install(
    old: &InstalledTool,
    new_bin_path: &Path,
    new_bundle_dir: Option<&Path>,
) -> Result<()> {
    if !same_path_normalized(&old.bin_path, new_bin_path) {
        remove_if_exists(&old.bin_path)?;
    }
    if let Some(old_bundle) = &old.bundle_dir
        && !new_bundle_dir.is_some_and(|new_bundle| same_path_normalized(old_bundle, new_bundle))
    {
        remove_bundle_and_empty_parent(old_bundle)?;
    }
    Ok(())
}

fn remove_bundle_and_empty_parent(bundle_dir: &Path) -> Result<()> {
    remove_if_exists(bundle_dir)?;
    if let Some(parent) = bundle_dir.parent() {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

fn lock_install_root(install_root: &Path) -> Result<File> {
    fs::create_dir_all(install_root)
        .with_context(|| format!("create install dir {}", install_root.display()))?;
    let lock_path = install_root.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open install lock {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    Ok(file)
}

fn load_manifest(install_root: &Path) -> Result<InstallManifest> {
    let path = install_root.join(MANIFEST_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(InstallManifest::default()),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let manifest: InstallManifest =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    if manifest.version != INSTALL_MANIFEST_VERSION {
        bail!(
            "unsupported install manifest version {} in {} (expected {INSTALL_MANIFEST_VERSION})",
            manifest.version,
            path.display()
        );
    }
    Ok(manifest)
}

fn save_manifest(install_root: &Path, manifest: &InstallManifest) -> Result<()> {
    let mut encoded = serde_json::to_string_pretty(manifest)?;
    encoded.push('\n');
    atomic_write_bytes(&install_root.join(MANIFEST_FILE), encoded.as_bytes(), false)
}

fn default_bin_dir_from(env_lookup: &impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        return env_lookup("LOCALAPPDATA")
            .filter(|val| !val.is_empty())
            .map(|dir| PathBuf::from(dir).join("weld").join("bin"))
            .ok_or_else(|| {
                anyhow!("cannot determine bin dir: set LOCALAPPDATA or pass --bin-dir")
            });
    }
    #[cfg(not(windows))]
    {
        home_dir_from(env_lookup)
            .map(|dir| dir.join(".local").join("bin"))
            .ok_or_else(|| anyhow!("cannot determine bin dir: set HOME or pass --bin-dir"))
    }
}

fn expand_tilde_from(raw: &str, env_lookup: &impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if raw == "~" {
        return home_dir_from(env_lookup)
            .ok_or_else(|| anyhow!("cannot expand '~' in install(bin_dir): HOME is not set"));
    }
    let rest = raw
        .strip_prefix("~/")
        .or_else(|| cfg!(windows).then(|| raw.strip_prefix("~\\")).flatten());
    if let Some(tail) = rest {
        let base = home_dir_from(env_lookup)
            .ok_or_else(|| anyhow!("cannot expand '~/' in install(bin_dir): HOME is not set"))?;
        return Ok(base.join(tail));
    }
    Ok(PathBuf::from(raw))
}

fn home_dir_from(env_lookup: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env_lookup("USERPROFILE")
            .filter(|val| !val.is_empty())
            .or_else(|| env_lookup("HOME").filter(|val| !val.is_empty()))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env_lookup("HOME")
            .filter(|val| !val.is_empty())
            .map(PathBuf::from)
    }
}

fn same_path_normalized(left: &Path, right: &Path) -> bool {
    normalized_abs_path(left) == normalized_abs_path(right)
}

fn normalized_abs_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = canonicalize_clean(path) {
        return canonical;
    }
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut cleaned = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                cleaned.pop();
            }
            other => cleaned.push(other.as_os_str()),
        }
    }
    cleaned
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "../../tests/unit_install.rs"]
mod tests;
