use std::path::Component;
use std::path::Path;

use anyhow::Result;
use anyhow::bail;

/// A canonical target label within the local repository (e.g. `//:app`, `//pkg/sub:lib`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetLabel {
    pub package: String,
    pub name: String,
}

/// A parsed CLI target specification or pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetPattern {
    Single(LabelRef),
    Subtree(String),
}

/// A parsed target label reference, optionally selecting a subtarget.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LabelRef {
    pub label: TargetLabel,
    pub subtarget: Option<String>,
}

impl TargetLabel {
    /// Parses a canonical label (`//:name`, `//pkg:name`, `//pkg`) or a relative `:name` label.
    pub fn parse(raw: &str, current_package: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("target label cannot be empty");
        }
        if let Some(name) = trimmed.strip_prefix(':') {
            return Self::new(current_package, name);
        }
        let Some(rest) = trimmed.strip_prefix("//") else {
            bail!("invalid target label '{trimmed}': expected '//', ':' prefix");
        };
        if let Some((pkg, name)) = rest.split_once(':') {
            if name.contains(':') {
                bail!("invalid target label '{trimmed}': multiple ':' separators");
            }
            return Self::new(pkg, name);
        }
        if rest.is_empty() {
            bail!("invalid target label '{trimmed}': root target requires ':name'");
        }
        let pkg = normalize_package(rest)?;
        let default_name = pkg.rsplit('/').next().unwrap_or(&pkg);
        Self::new(&pkg, default_name)
    }

    /// Constructs a validated label from package and target name.
    pub fn new(package: &str, name: &str) -> Result<Self> {
        let norm_pkg = normalize_package(package)?;
        validate_target_name(name)?;
        Ok(Self {
            package: norm_pkg,
            name: name.to_string(),
        })
    }

    /// Returns the canonical `//pkg:name` string form.
    pub fn canonical(&self) -> String {
        if self.package.is_empty() {
            format!("//:{}", self.name)
        } else {
            format!("//{}:{}", self.package, self.name)
        }
    }

    /// Returns a filesystem-safe relative path segment for staging or materialization.
    pub fn out_rel_dir(&self) -> String {
        if self.package.is_empty() {
            format!("root/{}", self.name)
        } else {
            // Keep //a:b disjoint from //a/b:c even when either output tree shrinks.
            let depth = self.package.split('/').count();
            format!("pkg/{depth}/{}/{}", self.package, self.name)
        }
    }
}

impl std::fmt::Display for TargetLabel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.canonical())
    }
}

impl TargetPattern {
    /// Parses a single target label or recursive pattern (`//...`, `//pkg/...`).
    pub fn parse(raw: &str, current_package: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed == "//..." {
            return Ok(Self::Subtree(String::new()));
        }
        if let Some(pkg) = trimmed
            .strip_prefix("//")
            .and_then(|rest| rest.strip_suffix("/..."))
        {
            return Ok(Self::Subtree(normalize_package(pkg)?));
        }
        Ok(Self::Single(LabelRef::parse(trimmed, current_package)?))
    }
}

impl LabelRef {
    /// Parses a label with an optional `[subtarget]` suffix.
    pub fn parse(raw: &str, current_package: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if let Some((label_part, rest)) = trimmed.split_once('[') {
            let Some(sub) = rest.strip_suffix(']') else {
                bail!("invalid subtarget syntax in '{trimmed}'");
            };
            if sub.contains('[') || sub.contains(']') {
                bail!("invalid subtarget name '{sub}' in '{trimmed}'");
            }
            let norm_sub = normalize_rel_path(sub)?;
            let label = TargetLabel::parse(label_part, current_package)?;
            return Ok(Self {
                label,
                subtarget: Some(norm_sub),
            });
        }
        Ok(Self {
            label: TargetLabel::parse(trimmed, current_package)?,
            subtarget: None,
        })
    }

    /// Returns the canonical `//pkg:name` or `//pkg:name[subtarget]` string form.
    pub fn canonical(&self) -> String {
        match &self.subtarget {
            Some(sub) => format!("{}[{sub}]", self.label.canonical()),
            None => self.label.canonical(),
        }
    }
}

/// Normalizes a repository-relative package path using forward slashes and rejects traversal.
pub fn normalize_package(raw: &str) -> Result<String> {
    if raw.is_empty() || raw == "." {
        return Ok(String::new());
    }
    normalize_rel_path(raw)
}

/// Normalizes a repository-relative file or directory path using `/` and rejects escapes.
pub fn normalize_rel_path(raw: &str) -> Result<String> {
    if raw.is_empty() {
        bail!("relative path cannot be empty");
    }
    if raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        bail!("invalid relative path '{raw}'");
    }
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(seg) => {
                let text = seg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path segment in '{raw}'"))?;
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

/// Joins a package path and a package-relative path into a normalized repo-relative path.
pub fn resolve_package_path(package: &str, raw_path: &str) -> Result<String> {
    let rel = normalize_rel_path(raw_path)?;
    if package.is_empty() {
        Ok(rel)
    } else {
        Ok(format!("{package}/{rel}"))
    }
}

/// Resolves a `.bzl` load target relative to `current_package` into a repo-relative path.
pub fn resolve_bzl_load(raw: &str, current_package: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(file) = trimmed.strip_prefix(':') {
        let norm_file = normalize_rel_path(file)?;
        return resolve_package_path(current_package, &norm_file);
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        let (pkg, file) = rest
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("invalid .bzl load label '{trimmed}': expected ':'"))?;
        let norm_pkg = normalize_package(pkg)?;
        let norm_file = normalize_rel_path(file)?;
        return resolve_package_path(&norm_pkg, &norm_file);
    }
    bail!("unsupported load path '{trimmed}': expected '//pkg:file.bzl' or ':file.bzl'");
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
    let Ok(rel) = cwd.strip_prefix(repo_root) else {
        return String::new();
    };
    let text = rel.to_string_lossy().replace('\\', "/");
    if text == "." { String::new() } else { text }
}

/// Returns true if `path` is excluded from repository package discovery and globs.
pub fn is_ignored_repo_entry(name: &str) -> bool {
    matches!(name, ".git" | "weld-out")
}

/// Validates a target or subtarget name segment.
pub fn validate_target_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('[')
        || name.contains(']')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        bail!("invalid target name '{name}'");
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit_label.rs"]
mod tests;
