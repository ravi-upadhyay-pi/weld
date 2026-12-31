use std::env;
use std::fs;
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
            return strip_git_suffix(parsed.path()).to_string();
        }
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let port = parsed
            .port()
            .map(|num| format!(":{num}"))
            .unwrap_or_default();
        let path = strip_git_suffix(parsed.path()).trim_start_matches('/');
        return format!("{host}{port}/{path}");
    }
    let slashes = trimmed.replace('\\', "/");
    strip_git_suffix(&slashes).to_string()
}

/// Resolves the default cache root from `$WELD_CACHE_DIR`, `$XDG_CACHE_HOME`, or `$HOME`.
pub fn default_cache_dir() -> Result<PathBuf> {
    if let Ok(explicit) = env::var("WELD_CACHE_DIR")
        && !explicit.is_empty()
    {
        return Ok(PathBuf::from(explicit));
    }
    if let Ok(xdg) = env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("weld"));
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(".cache").join("weld"));
    }
    bail!("cannot determine cache directory: set WELD_CACHE_DIR or HOME")
}

/// Returns the current checked-out branch name for `repo_root`, or `None` when detached.
pub fn current_branch(repo_root: &Path) -> Option<String> {
    let output = Command::new("git")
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

    /// Ensures a bare mirror exists locally for `url` and returns its path.
    pub fn ensure_bare_mirror(&self, url: &str) -> Result<PathBuf> {
        let origin_hash = sha256_bytes(normalize_git_origin(url).as_bytes());
        let mirror_dir = self.root.join("git").join(format!("{origin_hash}.git"));
        if mirror_dir.is_dir() {
            return Ok(mirror_dir);
        }
        let git_root = self.root.join("git");
        fs::create_dir_all(&git_root)
            .with_context(|| format!("create git cache dir {}", git_root.display()))?;
        let tmp = TempDir::new_in(&git_root)?;
        let status = Command::new("git")
            .args(["clone", "--bare", "--quiet", url])
            .arg(tmp.path())
            .status()
            .context("spawn git clone --bare")?;
        if !status.success() {
            bail!("git clone --bare failed for '{url}'");
        }
        let staged = tmp.keep();
        if let Err(err) = fs::rename(&staged, &mirror_dir) {
            if mirror_dir.is_dir() {
                let _ = remove_if_exists(&staged);
                return Ok(mirror_dir);
            }
            let _ = remove_if_exists(&staged);
            return Err(err).with_context(|| format!("install mirror {}", mirror_dir.display()));
        }
        Ok(mirror_dir)
    }

    /// Resolves a remote branch name to its exact commit SHA via `git ls-remote`.
    pub fn resolve_remote_ref(&self, url: &str, branch: &str) -> Result<String> {
        let ref_spec = format!("refs/heads/{branch}");
        let output = Command::new("git")
            .args(["ls-remote", url, &ref_spec])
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
        let sha = stdout
            .lines()
            .find_map(|line| line.split_whitespace().next())
            .ok_or_else(|| anyhow!("remote branch '{branch}' not found in '{url}'"))?;
        validate_commit_sha(sha)?;
        Ok(sha.to_string())
    }

    /// Exports `rev` into an immutable directory under `<cache>/checkouts/<rev>`.
    /// Skips network access if the checkout directory already exists.
    pub fn checkout_rev(&self, url: &str, rev: &str, trusted_fetch: bool) -> Result<PathBuf> {
        validate_commit_sha(rev)?;
        let checkouts_root = self.root.join("checkouts");
        let dest = checkouts_root.join(rev);
        if dest.is_dir() {
            return Ok(dest);
        }
        let mirror = self.ensure_bare_mirror(url)?;
        if !mirror_has_commit(&mirror, rev) {
            if !trusted_fetch {
                bail!("commit '{rev}' missing from local mirror for '{url}' in locked mode");
            }
            fetch_mirror(&mirror, url, rev)?;
        }
        fs::create_dir_all(&checkouts_root)
            .with_context(|| format!("create checkouts dir {}", checkouts_root.display()))?;
        let tmp = TempDir::new_in(&checkouts_root)?;
        extract_archive(&mirror, rev, tmp.path())?;
        let staged = tmp.keep();
        if let Err(err) = fs::rename(&staged, &dest) {
            if dest.is_dir() {
                let _ = remove_if_exists(&staged);
                return Ok(dest);
            }
            let _ = remove_if_exists(&staged);
            return Err(err).with_context(|| format!("install checkout {}", dest.display()));
        }
        Ok(dest)
    }
}

fn normalize_scp_url(raw: &str) -> Option<String> {
    if raw.contains("://") || raw.starts_with('/') {
        return None;
    }
    let (user_host, path) = raw.split_once(':')?;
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

fn validate_commit_sha(rev: &str) -> Result<()> {
    let valid_len = rev.len() == 40 || rev.len() == 64;
    if !valid_len || !rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid commit SHA '{rev}': expected 40 or 64 hex characters");
    }
    Ok(())
}

fn mirror_has_commit(mirror: &Path, rev: &str) -> bool {
    Command::new("git")
        .arg("--git-dir")
        .arg(mirror)
        .args(["cat-file", "-e", &format!("{rev}^{{commit}}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn fetch_mirror(mirror: &Path, url: &str, rev: &str) -> Result<()> {
    let status = Command::new("git")
        .arg("--git-dir")
        .arg(mirror)
        .args(["fetch", "--quiet", url, rev])
        .status()
        .context("spawn git fetch rev")?;
    if status.success() && mirror_has_commit(mirror, rev) {
        return Ok(());
    }
    let fallback = Command::new("git")
        .arg("--git-dir")
        .arg(mirror)
        .args(["fetch", "--quiet", "--prune", url, "+refs/*:refs/*"])
        .status()
        .context("spawn git fetch all")?;
    if !fallback.success() || !mirror_has_commit(mirror, rev) {
        bail!("failed to fetch commit '{rev}' from '{url}'");
    }
    Ok(())
}

fn extract_archive(mirror: &Path, rev: &str, dest: &Path) -> Result<()> {
    let mut child = Command::new("git")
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
    archive
        .unpack(dest)
        .with_context(|| format!("unpack archive for '{rev}'"))?;
    let output = child.wait_with_output().context("wait for git archive")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git archive failed for '{rev}': {}", stderr.trim());
    }
    Ok(())
}
