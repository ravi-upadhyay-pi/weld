use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::path::Component;
use std::path::Path;
use std::result::Result as StdResult;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::Error as DeError;

use crate::fs_util::canonicalize_clean;
use crate::fs_util::short_hash;

/// Deterministic identifier representing a resolved build configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigId(pub String);

impl ConfigId {
    /// Returns the raw configuration identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ConfigId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Canonical repository identifier (`""` for root, non-empty name for external repos).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepoId(pub String);

/// A canonical target label within a repository (`//pkg:name` or `@repo//pkg:name`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanonicalLabel {
    pub repo: RepoId,
    pub package: String,
    pub name: String,
}

/// A canonical label with an optional normalized `[subtarget]` suffix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LabelRef {
    pub target: CanonicalLabel,
    pub subtarget: Option<String>,
}

/// A canonical target label paired with a resolved build configuration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ConfiguredLabel {
    pub target: CanonicalLabel,
    pub config: ConfigId,
}

/// A parsed CLI target specification or pattern bound to a single repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetPattern {
    Single(LabelRef),
    Package(RepoId, String),
    Recursive(RepoId, String),
}

impl RepoId {
    /// Returns the root repository identifier.
    pub fn root() -> Self {
        Self(String::new())
    }

    /// Parses and validates a repository identifier (empty string allowed for root).
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() {
            return Ok(Self::root());
        }
        let invalid = raw == "."
            || raw == ".."
            || raw.contains('/')
            || raw.contains('\\')
            || raw.contains(':')
            || raw.contains('[')
            || raw.contains(']')
            || raw.contains('@')
            || raw.contains('\0')
            || raw.chars().any(char::is_whitespace);
        if invalid {
            bail!("invalid repository id '{raw}'");
        }
        Ok(Self(raw.to_string()))
    }

    /// Returns true if this identifies the root repository.
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the raw identifier string without a leading `@`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for RepoId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return Ok(());
        }
        write!(formatter, "@{}", self.0)
    }
}

impl CanonicalLabel {
    /// Constructs a validated label from repository, package, and target name.
    pub fn new(repo: RepoId, package: &str, name: &str) -> Result<Self> {
        let norm_package = normalize_package(package)?;
        validate_target_name(name)?;
        Ok(Self {
            repo,
            package: norm_package,
            name: name.to_string(),
        })
    }

    /// Parses `:name`, `//pkg`, `//pkg:name`, `@repo//pkg`, `@repo//pkg:name`, or `@//pkg:name`.
    pub fn parse(raw: &str, current_repo: &RepoId, current_package: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("target label cannot be empty");
        }
        if let Some(name) = trimmed.strip_prefix(':') {
            return Self::new(current_repo.clone(), current_package, name);
        }
        let (repo, rest) = split_repo_prefix(trimmed, current_repo)?;
        if let Some((pkg, name)) = rest.split_once(':') {
            if name.contains(':') {
                bail!("invalid target label '{trimmed}': multiple ':' separators");
            }
            return Self::new(repo, pkg, name);
        }
        if rest.is_empty() {
            bail!("invalid target label '{trimmed}': root target requires ':name'");
        }
        let pkg = normalize_package(rest)?;
        if pkg.is_empty() {
            bail!("invalid target label '{trimmed}': root target requires ':name'");
        }
        let name = pkg.rsplit('/').next().unwrap_or(&pkg).to_string();
        validate_target_name(&name)?;
        Ok(Self {
            repo,
            package: pkg,
            name,
        })
    }

    /// Returns the canonical `//pkg:name` or `@repo//pkg:name` string form.
    pub fn canonical(&self) -> String {
        if self.package.is_empty() {
            return format!("{}//:{}", self.repo, self.name);
        }
        format!("{}//{}:{}", self.repo, self.package, self.name)
    }

    /// Returns a collision-free relative output directory segment for this label.
    /// Depth prefix keeps `//:app` disjoint from `//_root:app` and `//a:b` from `//a/b:c`.
    pub fn out_rel_dir(&self) -> String {
        let repo_hash = short_hash(self.repo.as_str());
        if self.package.is_empty() {
            return format!("{repo_hash}/0/_root/{}", self.name);
        }
        let depth = self.package.split('/').count();
        format!("{repo_hash}/{depth}/{}/{}", self.package, self.name)
    }
}

impl Display for CanonicalLabel {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.canonical())
    }
}

impl Serialize for CanonicalLabel {
    fn serialize<S: Serializer>(&self, serializer: S) -> StdResult<S::Ok, S::Error> {
        serializer.serialize_str(&self.canonical())
    }
}

impl<'de> Deserialize<'de> for CanonicalLabel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> StdResult<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if !raw.contains(':') {
            return Err(DeError::custom(format!(
                "canonical label must include ':': '{raw}'"
            )));
        }
        let parsed = Self::parse(&raw, &RepoId::root(), "").map_err(DeError::custom)?;
        if parsed.canonical() != raw {
            return Err(DeError::custom(format!(
                "label is not canonical: '{raw}' (expected '{}')",
                parsed.canonical()
            )));
        }
        Ok(parsed)
    }
}

impl LabelRef {
    /// Parses a label with an optional `[subtarget]` suffix.
    pub fn parse(raw: &str, current_repo: &RepoId, current_package: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let Some((label_part, rest)) = trimmed.split_once('[') else {
            return Ok(Self {
                target: CanonicalLabel::parse(trimmed, current_repo, current_package)?,
                subtarget: None,
            });
        };
        let Some(sub) = rest.strip_suffix(']') else {
            bail!("invalid subtarget syntax in '{trimmed}'");
        };
        if sub.contains('[') || sub.contains(']') {
            bail!("invalid subtarget name '{sub}' in '{trimmed}'");
        }
        let norm_sub = normalize_rel_path(sub)?;
        let target = CanonicalLabel::parse(label_part, current_repo, current_package)?;
        Ok(Self {
            target,
            subtarget: Some(norm_sub),
        })
    }

    /// Returns the canonical label string with optional `[subtarget]`.
    pub fn canonical(&self) -> String {
        match &self.subtarget {
            Some(sub) => format!("{}[{sub}]", self.target.canonical()),
            None => self.target.canonical(),
        }
    }
}

impl Display for LabelRef {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.canonical())
    }
}

impl Display for ConfiguredLabel {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.target, self.config)
    }
}

impl TargetPattern {
    /// Parses a single target, package wildcard (`:all`, `//pkg:all`), or recursive pattern.
    /// Recursive `//...` always binds to `current_repo` and never crosses repository boundaries.
    pub fn parse(raw: &str, current_repo: &RepoId, current_package: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed == ":all" {
            return Ok(Self::Package(
                current_repo.clone(),
                normalize_package(current_package)?,
            ));
        }
        if let Ok((repo, rest)) = split_repo_prefix(trimmed, current_repo)
            && let Some(pattern) = parse_repo_pattern(trimmed, repo, rest)?
        {
            return Ok(pattern);
        }
        Ok(Self::Single(LabelRef::parse(
            trimmed,
            current_repo,
            current_package,
        )?))
    }
}

/// Normalizes a repository-relative package path (`""` for root) and rejects traversal.
pub fn normalize_package(raw: &str) -> Result<String> {
    if raw.is_empty() || raw == "." {
        return Ok(String::new());
    }
    if raw.contains(':')
        || raw.contains('[')
        || raw.contains(']')
        || raw.chars().any(|ch| ch.is_ascii_whitespace())
    {
        bail!("invalid package path '{raw}'");
    }
    normalize_rel_path(raw)
}

/// Normalizes a repository-relative path using `/` separators and rejects escapes.
pub fn normalize_rel_path(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        bail!("invalid relative path '{raw}'");
    }
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(segment) => {
                let text = segment
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF-8 path segment in '{raw}'"))?;
                parts.push(text);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal or root component rejected in '{raw}'");
            }
        }
    }
    if parts.is_empty() {
        bail!("relative path '{raw}' resolves to empty path");
    }
    Ok(parts.join("/"))
}

/// Joins a normalized package path and package-relative path into a repo-relative path.
pub fn join_repo_rel(package: &str, raw_path: &str) -> Result<String> {
    let rel = normalize_rel_path(raw_path)?;
    if package.is_empty() {
        return Ok(rel);
    }
    Ok(format!("{package}/{rel}"))
}

/// Returns true if `raw` is already a canonical relative path with `/` separators and no escapes.
pub(crate) fn is_normalized_rel_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\\') || raw.contains('\0') {
        return false;
    }
    if raw
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return false;
    }
    Path::new(raw)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
}

/// Returns true if `raw` begins with a target label prefix (`:`, `//`, or `@`).
pub fn is_label_like(raw: &str) -> bool {
    raw.starts_with(':') || raw.starts_with("//") || raw.starts_with('@')
}

/// Returns true if normalized package `pkg` equals `prefix` or is nested beneath `prefix/`.
pub fn package_matches_prefix(pkg: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || pkg == prefix
        || pkg
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.starts_with('/'))
}

/// Parses recursive (`...`, `pkg/...`) and package-wildcard (`pkg:all`) patterns after repo prefix splitting.
pub(crate) fn parse_repo_pattern(
    trimmed: &str,
    repo: RepoId,
    rest: &str,
) -> Result<Option<TargetPattern>> {
    if rest == "..." {
        return Ok(Some(TargetPattern::Recursive(repo, String::new())));
    }
    if let Some(pkg) = rest.strip_suffix("/...") {
        if pkg.is_empty() {
            bail!("invalid recursive target pattern '{trimmed}'");
        }
        return Ok(Some(TargetPattern::Recursive(
            repo,
            normalize_package(pkg)?,
        )));
    }
    if let Some(pkg) = rest.strip_suffix(":all") {
        return Ok(Some(TargetPattern::Package(repo, normalize_package(pkg)?)));
    }
    Ok(None)
}

/// Resolves a `.bzl` load label into `(repo, repo_relative_path)`.
pub fn resolve_bzl_load(
    raw: &str,
    current_repo: &RepoId,
    current_package: &str,
) -> Result<(RepoId, String)> {
    let trimmed = raw.trim();
    let (repo, raw_pkg, file) = if let Some(file) = trimmed.strip_prefix(':') {
        (current_repo.clone(), current_package, file)
    } else {
        let (repo, rest) = split_repo_prefix(trimmed, current_repo).map_err(|_| {
            anyhow!("unsupported load path '{trimmed}': expected '//pkg:file.bzl' or ':file.bzl'")
        })?;
        let (pkg, file) = rest
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid .bzl load label '{trimmed}': expected ':'"))?;
        (repo, pkg, file)
    };
    if file.contains(':') {
        bail!("invalid .bzl load label '{trimmed}': multiple ':' separators");
    }
    let path = join_repo_rel(&normalize_package(raw_pkg)?, file)?;
    Ok((repo, path))
}

/// Extracts the inner label from `$(location <label>)` or `$(exe <label>)` syntax.
pub fn unwrap_location_ref(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("$(location ")
        .or_else(|| trimmed.strip_prefix("$(exe "))?;
    let inner = rest.strip_suffix(')')?.trim();
    if inner.is_empty()
        || inner.contains(')')
        || inner.contains("$(")
        || inner.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(inner)
}

/// Scans `text` for `$(location <ref>)` and `$(exe <ref>)` macros, returning `(ref, is_exec)` pairs.
pub fn scan_embedded_locations(text: &str) -> Vec<(&str, bool)> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("$(") {
        let after = &rest[start + 2..];
        let Some(end) = after.find(')') else {
            break;
        };
        let body = &after[..end];
        if let Some(nested) = body.find("$(") {
            rest = &after[nested..];
            continue;
        }
        if let Some((inner, is_exec)) = body
            .strip_prefix("exe ")
            .map(|raw| (raw.trim(), true))
            .or_else(|| {
                body.strip_prefix("location ")
                    .map(|raw| (raw.trim(), false))
            })
            && !inner.is_empty()
            && !inner.chars().any(char::is_whitespace)
        {
            refs.push((inner, is_exec));
        }
        rest = &after[end + 1..];
    }
    refs
}

/// Returns the parent directory of a normalized repo-relative path (`""` for root files).
pub fn parent_rel_dir(rel_path: &str) -> String {
    match rel_path.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

/// Infers the package path for `cwd` relative to `repo_root`, defaulting to root (`""`).
pub fn infer_current_package(repo_root: &Path, cwd: &Path) -> String {
    let rel_buf = match cwd.strip_prefix(repo_root) {
        Ok(path) => path.to_path_buf(),
        Err(_) => {
            let Some(canon) = canonicalize_clean(cwd).ok() else {
                return String::new();
            };
            let Ok(path) = canon.strip_prefix(repo_root) else {
                return String::new();
            };
            path.to_path_buf()
        }
    };
    let text = rel_buf.to_string_lossy().replace('\\', "/");
    if text == "." { String::new() } else { text }
}

/// Directory names unconditionally excluded from repository discovery, globs, and Git scans.
pub const BUILTIN_IGNORED_DIRS: &[&str] = &[".git", "weld-out", "buck-out"];

/// Returns true if an entry name is always excluded from repository discovery and globs.
pub fn is_ignored_repo_entry(name: &str) -> bool {
    BUILTIN_IGNORED_DIRS.contains(&name)
}

/// Validates a target name segment, rejecting separators, brackets, whitespace, and dot segments.
pub fn validate_target_name(name: &str) -> Result<()> {
    let invalid = name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('[')
        || name.contains(']')
        || name.contains('\0')
        || name.chars().any(char::is_whitespace)
        || name == "."
        || name == "..";
    if invalid {
        bail!("invalid target name '{name}'");
    }
    Ok(())
}

pub(crate) fn split_repo_prefix<'a>(
    raw: &'a str,
    default_repo: &RepoId,
) -> Result<(RepoId, &'a str)> {
    if let Some(after_at) = raw.strip_prefix('@') {
        let Some((repo_name, rest)) = after_at.split_once("//") else {
            bail!("invalid target label '{raw}': expected '//' after repository name");
        };
        return Ok((RepoId::parse(repo_name)?, rest));
    }
    if let Some(rest) = raw.strip_prefix("//") {
        return Ok((default_repo.clone(), rest));
    }
    bail!("invalid target label '{raw}': expected '//', '@repo//', or ':' prefix");
}

#[cfg(test)]
#[path = "../../tests/unit_label.rs"]
mod tests;
