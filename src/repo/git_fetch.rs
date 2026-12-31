use std::env;
use std::fs;
#[cfg(unix)]
use std::fs::DirBuilder;
use std::fs::File;
use std::fs::OpenOptions;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tar::Archive;
use tempfile::TempDir;
use url::Url;

use crate::fs_util::remove_if_exists;
use crate::fs_util::sha256_bytes;

/// Local cache managing bare Git mirrors and immutable commit checkouts.
#[derive(Debug, Clone)]
pub struct GitCache {
    pub root: PathBuf,
}

/// Normalizes SCP, SSH, HTTPS, `file://`, and local Git URLs so diamond deps unify.
pub fn normalize_git_origin(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(scp) = normalize_scp_url(trimmed) {
        return scp;
    }
    if trimmed.contains("://")
        && let Ok(parsed) = Url::parse(trimmed)
    {
        if parsed.scheme() == "file" {
            let file_text = parsed
                .to_file_path()
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|()| parsed.path().to_string());
            return strip_git_suffix(&file_text).to_string();
        }
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let port = match (parsed.scheme(), parsed.port()) {
            ("ssh", Some(22)) | (_, None) => String::new(),
            (_, Some(num)) => format!(":{num}"),
        };
        let path = strip_git_suffix(parsed.path()).trim_start_matches('/');
        return format!("{host}{port}/{path}");
    }
    let slashes = trimmed.replace('\\', "/");
    strip_git_suffix(&slashes).to_string()
}

/// Resolves the default cache root from environment variables across Unix and Windows.
pub fn default_cache_dir() -> Result<PathBuf> {
    if let Some(explicit) = non_empty_env("WELD_CACHE_DIR") {
        return Ok(PathBuf::from(explicit));
    }
    if let Some(xdg) = non_empty_env("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("weld"));
    }
    if let Some(home) = non_empty_env("HOME") {
        return Ok(PathBuf::from(home).join(".cache").join("weld"));
    }
    if let Some(local_app_data) = non_empty_env("LOCALAPPDATA") {
        return Ok(PathBuf::from(local_app_data).join("weld"));
    }
    if let Some(user_profile) = non_empty_env("USERPROFILE") {
        return Ok(PathBuf::from(user_profile).join(".cache").join("weld"));
    }
    if let Some(scratch) = non_empty_env("WELD_SCRATCH_PATH") {
        return temp_fallback_cache_dir(PathBuf::from(scratch));
    }
    if let Some(tmp_dir) = non_empty_env("TMPDIR") {
        return temp_fallback_cache_dir(PathBuf::from(tmp_dir));
    }
    temp_fallback_cache_dir(env::temp_dir())
}

/// Returns the current checked-out branch name for `repo_root`, or `None` when detached.
pub fn current_branch(repo_root: &Path) -> Option<String> {
    let output = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

impl GitCache {
    /// Creates a `GitCache` rooted at `root`.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Creates a `GitCache` at the platform default cache directory.
    pub fn default_location() -> Result<Self> {
        Ok(Self::new(default_cache_dir()?))
    }

    /// Resolves an exact remote branch ref to its commit SHA via `git ls-remote`.
    /// Returns `Ok(None)` when the remote responds cleanly without that branch.
    pub fn resolve_remote_ref(&self, url: &str, branch: &str) -> Result<Option<String>> {
        validate_branch_name(branch)?;
        let ref_spec = format!("refs/heads/{branch}");
        let output = git_command()
            .args(["ls-remote", "--", url, &ref_spec])
            .output()
            .context("spawn git ls-remote")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "git ls-remote failed for '{url}' ({branch}): {}",
                stderr.trim()
            );
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(sha) = stdout.lines().find_map(|line| {
            let mut cols = line.split_whitespace();
            let candidate_sha = cols.next()?;
            let ref_name = cols.next()?;
            (ref_name == ref_spec).then_some(candidate_sha)
        }) else {
            return Ok(None);
        };
        validate_commit_sha(sha)?;
        Ok(Some(sha.to_string()))
    }

    /// Exports `rev` into an immutable directory under `<cache>/checkouts/<rev>`.
    /// Reuses existing checkouts without network access; `offline` blocks clones and fetches.
    pub fn checkout_rev(&self, url: &str, rev: &str, offline: bool) -> Result<PathBuf> {
        validate_commit_sha(rev)?;
        let checkouts_root = self.root.join("checkouts");
        let dest = checkouts_root.join(rev);
        if dest.is_dir() {
            return Ok(dest);
        }
        let origin_hash = sha256_bytes(normalize_git_origin(url).as_bytes());
        let _lock = self.lock_mirror(&origin_hash)?;
        let mirror = self.ensure_bare_mirror_unlocked(url, &origin_hash, offline)?;
        if !mirror_has_commit(&mirror, rev) {
            if offline {
                bail!("commit '{rev}' missing from local mirror for '{url}' in offline mode");
            }
            fetch_mirror(&mirror, url, rev)?;
        }
        fs::create_dir_all(&checkouts_root)
            .with_context(|| format!("create checkouts dir {}", checkouts_root.display()))?;
        let tmp = TempDir::new_in(&checkouts_root)?;
        extract_archive(&mirror, rev, tmp.path())?;
        install_dir_atomic(tmp, &dest, "checkout")
    }

    fn lock_mirror(&self, origin_hash: &str) -> Result<File> {
        let git_root = self.root.join("git");
        fs::create_dir_all(&git_root)
            .with_context(|| format!("create git cache dir {}", git_root.display()))?;
        let lock_path = git_root.join(format!("{origin_hash}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open git mirror lock {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("lock git mirror {}", lock_path.display()))?;
        Ok(file)
    }

    fn ensure_bare_mirror_unlocked(
        &self,
        url: &str,
        origin_hash: &str,
        offline: bool,
    ) -> Result<PathBuf> {
        let git_root = self.root.join("git");
        let mirror_dir = git_root.join(format!("{origin_hash}.git"));
        if mirror_dir.is_dir() {
            return Ok(mirror_dir);
        }
        if offline {
            bail!("git mirror missing for '{url}' in offline mode");
        }
        fs::create_dir_all(&git_root)
            .with_context(|| format!("create git cache dir {}", git_root.display()))?;
        let tmp = TempDir::new_in(&git_root)?;
        let output = git_command()
            .args(["clone", "--bare", "--quiet", "--", url])
            .arg(tmp.path())
            .output()
            .context("spawn git clone --bare")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("git clone --bare failed for '{url}': {}", stderr.trim());
        }
        install_dir_atomic(tmp, &mirror_dir, "mirror")
    }
}

fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
    cmd
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn temp_fallback_cache_dir(base: PathBuf) -> Result<PathBuf> {
    #[cfg(unix)]
    let dir = base.join(format!("weld-cache-{}", unsafe { libc::geteuid() }));
    #[cfg(not(unix))]
    let dir = base.join("weld-cache");
    ensure_private_cache_dir(&dir)?;
    Ok(dir)
}

#[cfg(unix)]
fn ensure_private_cache_dir(dir: &Path) -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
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
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(dir)
                .with_context(|| format!("create temp cache dir {}", dir.display()))?;
            let meta = fs::symlink_metadata(dir)
                .with_context(|| format!("stat temp cache dir {}", dir.display()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                bail!(
                    "temp cache dir {} failed ownership verification",
                    dir.display()
                );
            }
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("stat temp cache dir {}", dir.display())),
    }
}

#[cfg(not(unix))]
fn ensure_private_cache_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create temp cache dir {}", dir.display()))
}

fn install_dir_atomic(tmp: TempDir, dest: &Path, label: &str) -> Result<PathBuf> {
    let staged = tmp.keep();
    if let Err(err) = fs::rename(&staged, dest) {
        let _ = remove_if_exists(&staged);
        if dest.is_dir() {
            return Ok(dest.to_path_buf());
        }
        return Err(err).with_context(|| format!("install {label} {}", dest.display()));
    }
    Ok(dest.to_path_buf())
}

fn normalize_scp_url(raw: &str) -> Option<String> {
    if raw.contains("://") || raw.starts_with('/') {
        return None;
    }
    let (user_host, path) = raw.split_once(':')?;
    if user_host.contains('/')
        || user_host.contains('\\')
        || user_host.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (_, host) = user_host.split_once('@')?;
    if host.is_empty() || path.is_empty() || path.contains('\\') {
        return None;
    }
    Some(format!(
        "{}/{}",
        host.to_ascii_lowercase(),
        strip_git_suffix(path).trim_start_matches('/')
    ))
}

fn strip_git_suffix(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
}

fn validate_branch_name(branch: &str) -> Result<()> {
    let invalid = branch.is_empty()
        || branch.starts_with('-')
        || branch.contains('*')
        || branch.contains('?')
        || branch.contains('[')
        || branch.contains('\0')
        || branch.chars().any(char::is_whitespace);
    if invalid {
        bail!("invalid branch name '{branch}'");
    }
    Ok(())
}

fn validate_commit_sha(rev: &str) -> Result<()> {
    let valid_len = rev.len() == 40 || rev.len() == 64;
    if !valid_len
        || !rev
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        bail!("invalid commit SHA '{rev}': expected 40 or 64 lowercase hex characters");
    }
    Ok(())
}

fn mirror_has_commit(mirror: &Path, rev: &str) -> bool {
    git_command()
        .arg("--git-dir")
        .arg(mirror)
        .args(["cat-file", "-e", &format!("{rev}^{{commit}}")])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn fetch_mirror(mirror: &Path, url: &str, rev: &str) -> Result<()> {
    let direct = git_command()
        .arg("--git-dir")
        .arg(mirror)
        .args(["fetch", "--quiet", "--", url, rev])
        .output()
        .context("spawn git fetch rev")?;
    if direct.status.success() && mirror_has_commit(mirror, rev) {
        return Ok(());
    }
    let fallback = git_command()
        .arg("--git-dir")
        .arg(mirror)
        .args(["fetch", "--quiet", "--prune", "--", url, "+refs/*:refs/*"])
        .output()
        .context("spawn git fetch all")?;
    if !fallback.status.success() || !mirror_has_commit(mirror, rev) {
        let stderr = String::from_utf8_lossy(&fallback.stderr);
        bail!(
            "failed to fetch commit '{rev}' from '{url}': {}",
            stderr.trim()
        );
    }
    Ok(())
}

fn extract_archive(mirror: &Path, rev: &str, dest: &Path) -> Result<()> {
    let mut child = git_command()
        .arg("--git-dir")
        .arg(mirror)
        .args(["archive", "--format=tar", rev])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn git archive")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("missing git archive stdout pipe"))?;
    let mut archive = Archive::new(stdout);
    if let Err(err) = archive.unpack(dest) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err).with_context(|| format!("unpack archive for '{rev}'"));
    }
    let output = child.wait_with_output().context("wait for git archive")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git archive failed for '{rev}': {}", stderr.trim());
    }
    Ok(())
}
