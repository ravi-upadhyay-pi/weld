use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::thread;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tar::Archive;
use tar::EntryType;
use tempfile::TempDir;
use url::Url;

use crate::fs_util::ensure_private_cache_dir;
use crate::fs_util::non_empty_env_os;
use crate::fs_util::remove_if_exists;
use crate::fs_util::sha256_bytes;
use crate::fs_util::user_cache_base_dir;
use crate::fs_util::validate_symlink_map;
use crate::fs_util::validate_tree_symlink;
use crate::model::label::normalize_rel_path;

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
                .unwrap_or_else(|()| percent_decode_utf8(parsed.path()));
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
    if let Some(explicit) = non_empty_env_os("WELD_CACHE_DIR") {
        return Ok(PathBuf::from(explicit));
    }
    if let Some(base) = user_cache_base_dir() {
        return Ok(base);
    }
    if let Some(scratch) = non_empty_env_os("WELD_SCRATCH_PATH") {
        return temp_fallback_cache_dir(PathBuf::from(scratch));
    }
    if let Some(tmp_dir) = non_empty_env_os("TMPDIR") {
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

    /// Returns the root directory backing mirrors, checkouts, and scratch builds.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves an exact remote branch ref to its commit SHA via `git ls-remote`.
    /// Returns `Ok(None)` when the remote responds cleanly without that branch.
    pub fn resolve_remote_ref(&self, url: &str, branch: &str) -> Result<Option<String>> {
        validate_branch_name(branch)?;
        let ref_spec = format!("refs/heads/{branch}");
        let refs = ls_remote(url, &[&ref_spec], branch)?;
        let Some(sha) = refs.get(&ref_spec) else {
            return Ok(None);
        };
        validate_commit_sha(sha)?;
        Ok(Some(sha.clone()))
    }

    /// Resolves `rev` (commit SHA, tag with `^{}` peeling, branch, or `HEAD` when omitted) to a commit SHA.
    pub fn resolve_git_rev(&self, url: &str, rev: Option<&str>, offline: bool) -> Result<String> {
        let Some(raw) = rev else {
            if offline {
                bail!("cannot resolve HEAD for '{url}' in offline mode; pass --rev <sha>");
            }
            let refs = ls_remote(url, &["HEAD"], "HEAD")?;
            let sha = refs
                .get("HEAD")
                .ok_or_else(|| anyhow!("HEAD not found in '{url}'"))?;
            validate_commit_sha(sha)?;
            return Ok(sha.clone());
        };
        if is_commit_sha(raw) {
            return Ok(raw.to_string());
        }
        if offline {
            bail!(
                "cannot resolve git ref '{raw}' for '{url}' in offline mode; pass a full commit SHA"
            );
        }
        validate_branch_name(raw)?;
        let peeled_tag = format!("refs/tags/{raw}^{{}}");
        let tag_ref = format!("refs/tags/{raw}");
        let head_ref = format!("refs/heads/{raw}");
        let refs = ls_remote(url, &[&peeled_tag, &tag_ref, &head_ref], raw)?;
        let sha = refs
            .get(&peeled_tag)
            .or_else(|| refs.get(&tag_ref))
            .or_else(|| refs.get(&head_ref))
            .ok_or_else(|| anyhow!("git ref '{raw}' not found in '{url}'"))?;
        validate_commit_sha(sha)?;
        Ok(sha.clone())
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
        if dest.is_dir() {
            return Ok(dest);
        }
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

fn temp_fallback_cache_dir(base: PathBuf) -> Result<PathBuf> {
    #[cfg(unix)]
    let dir = base.join(format!("weld-cache-{}", unsafe { libc::geteuid() }));
    #[cfg(not(unix))]
    let dir = base.join("weld-cache");
    ensure_private_cache_dir(&dir)?;
    Ok(dir)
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

fn ls_remote(url: &str, refs: &[&str], label: &str) -> Result<BTreeMap<String, String>> {
    let output = git_command()
        .args(["ls-remote", "--", url])
        .args(refs)
        .output()
        .context("spawn git ls-remote")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git ls-remote failed for '{url}' ({label}): {}",
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut resolved = BTreeMap::new();
    for line in stdout.lines() {
        let mut cols = line.split_whitespace();
        if let (Some(sha), Some(ref_name)) = (cols.next(), cols.next()) {
            resolved.insert(ref_name.to_string(), sha.to_string());
        }
    }
    Ok(resolved)
}

fn is_commit_sha(rev: &str) -> bool {
    (rev.len() == 40 || rev.len() == 64)
        && rev
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_commit_sha(rev: &str) -> Result<()> {
    if !is_commit_sha(rev) {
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
    if !fallback.status.success() {
        let stderr = String::from_utf8_lossy(&fallback.stderr);
        bail!(
            "failed to fetch commit '{rev}' from '{url}': {}",
            stderr.trim()
        );
    }
    if !mirror_has_commit(mirror, rev) {
        let direct_err = String::from_utf8_lossy(&direct.stderr);
        let detail = direct_err.trim();
        if detail.is_empty() {
            bail!("commit '{rev}' was not found as a commit object on '{url}'");
        }
        bail!("commit '{rev}' was not found as a commit object on '{url}': {detail}");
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
    let mut stderr = child.stderr.take();
    let (unpack_result, stderr_bytes) = thread::scope(|scope| {
        let err_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let mut archive = Archive::new(stdout);
        let result = unpack_archive_safely(&mut archive, dest, rev);
        // Drain trailing tar block padding so `git archive` does not exit on SIGPIPE.
        if result.is_ok() {
            let _ = io::copy(&mut archive.into_inner(), &mut io::sink());
        } else {
            drop(archive);
            let _ = child.kill();
        }
        let err_bytes = err_handle.join().unwrap_or_default();
        (result, err_bytes)
    });
    let status = child.wait().context("wait for git archive")?;
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let detail = stderr_text.trim();
        if let Err(err) = unpack_result {
            if detail.is_empty() {
                return Err(err).with_context(|| format!("unpack archive for '{rev}'"));
            }
            bail!("git archive failed for '{rev}': {detail} (unpack error: {err})");
        }
        bail!("git archive failed for '{rev}': {detail}");
    }
    if let Err(err) = unpack_result {
        return Err(err).with_context(|| format!("unpack archive for '{rev}'"));
    }
    Ok(())
}

fn unpack_archive_safely<R: Read>(archive: &mut Archive<R>, dest: &Path, rev: &str) -> Result<()> {
    let mut symlinks = BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        match entry.header().entry_type() {
            EntryType::Symlink => {
                let entry_rel = normalize_rel_path(&entry.path()?.to_string_lossy())?;
                let target_path = entry
                    .link_name()?
                    .ok_or_else(|| anyhow!("missing symlink target at '{entry_rel}'"))?;
                let target = target_path
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF-8 symlink target at '{entry_rel}'"))?;
                validate_tree_symlink(&entry_rel, target)?;
                symlinks.insert(entry_rel, target.to_string());
            }
            EntryType::Link => {
                bail!("hardlink entry rejected in archive for '{rev}'");
            }
            _ => {}
        }
        if !entry.unpack_in(dest)? {
            bail!("unsafe archive entry path in '{rev}'");
        }
    }
    validate_symlink_map(&symlinks)
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[idx + 1]), hex_nibble(bytes[idx + 2]))
        {
            decoded.push((hi << 4) | lo);
            idx += 3;
            continue;
        }
        decoded.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
