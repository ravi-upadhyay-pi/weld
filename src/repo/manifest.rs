use std::collections::BTreeMap;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::repo::toml::TomlValue;
use crate::repo::toml::parse_toml;

/// Parsed `REPO.toml` manifest describing repository identity, deps, toolchains, and config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoManifest {
    pub name: String,
    pub deps: BTreeMap<String, DepSpec>,
    pub toolchains: Vec<String>,
    pub config: BTreeMap<String, BTreeMap<String, String>>,
    pub ignore: Vec<String>,
    pub remote_cache: Option<RemoteCacheConfig>,
}

/// Dependency declaration inside `[deps]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepSpec {
    Git {
        url: String,
        rev: Option<String>,
        branch: Option<String>,
        branches: Option<BranchPolicy>,
        subdir: Option<String>,
    },
    Path {
        path: String,
        subdir: Option<String>,
    },
}

/// Declarative branch selection policy (`branches = { "pr" = "target", "*" = "*", default = "main" }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchPolicy {
    pub rules: BTreeMap<String, String>,
    pub default: Option<String>,
}

/// Remote cache endpoint configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCacheConfig {
    pub address: String,
    pub upload: bool,
    pub tls: bool,
}

/// Local path override entry used in `WORKSPACE.toml` and `.weld.local.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathOverride {
    pub path: String,
    pub subdir: Option<String>,
}

/// Parsed `WORKSPACE.toml` multi-repo workspace manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceManifest {
    pub members: Vec<String>,
    pub repos: BTreeMap<String, PathOverride>,
}

/// Single locked external repository entry persisted in `REPO.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedRepo {
    pub name: String,
    pub origin: String,
    pub subdir: Option<String>,
    pub rev: String,
}

/// Parsed `REPO.lock` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockFile {
    pub repos: Vec<LockedRepo>,
}

/// Parsed optional gitignored `.weld.local.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalConfig {
    pub repos: BTreeMap<String, PathOverride>,
    pub remote_cache: Option<RemoteCacheConfig>,
    pub config: BTreeMap<String, BTreeMap<String, String>>,
}

impl BranchPolicy {
    /// Resolves ordered remote branch candidates for `current_branch`.
    /// Exact mappings emit a single branch with no fallback; wildcard rules may fall back to `default`.
    pub fn resolve_candidates(&self, current_branch: Option<&str>) -> Result<Vec<String>> {
        if let Some(branch) = current_branch {
            if let Some(mapped) = self.rules.get(branch) {
                return Ok(vec![expand_branch_target(mapped, branch)]);
            }
            if let Some(wildcard) = self.rules.get("*") {
                let mut candidates = vec![expand_branch_target(wildcard, branch)];
                if let Some(default) = &self.default
                    && default != &candidates[0]
                {
                    candidates.push(default.clone());
                }
                return Ok(candidates);
            }
        }
        self.default
            .clone()
            .map(|default| vec![default])
            .ok_or_else(|| anyhow!("no branch policy rule matches {:?}", current_branch))
    }
}

/// Parses a `REPO.toml` document, rejecting unknown sections and mistyped fields.
pub fn parse_repo_manifest(input: &str) -> Result<RepoManifest> {
    let table = parse_toml(input)?;
    reject_unknown_keys(
        &table,
        &[
            "repo",
            "deps",
            "toolchains",
            "config",
            "project",
            "remote_cache",
        ],
        "REPO.toml",
    )?;
    let name = match optional_table(&table, "repo", "REPO.toml")? {
        Some(repo) => {
            reject_unknown_keys(repo, &["name"], "[repo]")?;
            optional_string(repo, "name")?.unwrap_or_default()
        }
        None => String::new(),
    };
    let deps = parse_deps(optional_table(&table, "deps", "REPO.toml")?)?;
    let toolchains = match optional_table(&table, "toolchains", "REPO.toml")? {
        Some(section) => {
            reject_unknown_keys(section, &["register"], "[toolchains]")?;
            parse_string_list(section, "register")?
        }
        None => Vec::new(),
    };
    let config = parse_config_sections(optional_table(&table, "config", "REPO.toml")?)?;
    let ignore = match optional_table(&table, "project", "REPO.toml")? {
        Some(section) => {
            reject_unknown_keys(section, &["ignore"], "[project]")?;
            parse_string_list(section, "ignore")?
        }
        None => Vec::new(),
    };
    let remote_cache = optional_table(&table, "remote_cache", "REPO.toml")?
        .map(parse_remote_cache)
        .transpose()?;
    Ok(RepoManifest {
        name,
        deps,
        toolchains,
        config,
        ignore,
        remote_cache,
    })
}

/// Parses a `WORKSPACE.toml` document, rejecting unknown sections and mistyped fields.
pub fn parse_workspace_manifest(input: &str) -> Result<WorkspaceManifest> {
    let table = parse_toml(input)?;
    reject_unknown_keys(&table, &["workspace", "repos"], "WORKSPACE.toml")?;
    let members = match optional_table(&table, "workspace", "WORKSPACE.toml")? {
        Some(section) => {
            reject_unknown_keys(section, &["members"], "[workspace]")?;
            parse_string_list(section, "members")?
        }
        None => Vec::new(),
    };
    let repos = parse_path_overrides(optional_table(&table, "repos", "WORKSPACE.toml")?)?;
    Ok(WorkspaceManifest { members, repos })
}

/// Parses a `REPO.lock` document containing `[[repo]]` entries.
pub fn parse_lock_file(input: &str) -> Result<LockFile> {
    let table = parse_toml(input)?;
    reject_unknown_keys(&table, &["repo"], "REPO.lock")?;
    let Some(raw_entries) = table.get("repo") else {
        return Ok(LockFile::default());
    };
    let entries = raw_entries
        .as_array()
        .ok_or_else(|| anyhow!("REPO.lock 'repo' must be an array of tables"))?;
    let mut repos = Vec::with_capacity(entries.len());
    for entry in entries {
        let map = entry
            .as_table()
            .ok_or_else(|| anyhow!("REPO.lock [[repo]] entry must be a table"))?;
        reject_unknown_keys(map, &["name", "origin", "subdir", "rev"], "[[repo]]")?;
        repos.push(LockedRepo {
            name: require_string(map, "name")?,
            origin: require_string(map, "origin")?,
            subdir: optional_string(map, "subdir")?,
            rev: require_string(map, "rev")?,
        });
    }
    Ok(LockFile { repos })
}

/// Serializes a `LockFile` deterministically sorted by `(name, origin, subdir)`.
pub fn format_lock_file(lock: &LockFile) -> String {
    let mut entries = lock.repos.clone();
    entries.sort_by(|left, right| {
        (&left.name, &left.origin, &left.subdir).cmp(&(&right.name, &right.origin, &right.subdir))
    });
    let mut out = String::new();
    for entry in entries {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("[[repo]]\n");
        out.push_str(&format!("name = {}\n", quote_toml(&entry.name)));
        out.push_str(&format!("origin = {}\n", quote_toml(&entry.origin)));
        if let Some(subdir) = &entry.subdir {
            out.push_str(&format!("subdir = {}\n", quote_toml(subdir)));
        }
        out.push_str(&format!("rev = {}\n", quote_toml(&entry.rev)));
    }
    out
}

/// Parses an optional `.weld.local.toml` file, rejecting unknown sections and mistyped fields.
pub fn parse_local_config(input: &str) -> Result<LocalConfig> {
    let table = parse_toml(input)?;
    reject_unknown_keys(
        &table,
        &["repos", "remote_cache", "config"],
        ".weld.local.toml",
    )?;
    let repos = parse_path_overrides(optional_table(&table, "repos", ".weld.local.toml")?)?;
    let remote_cache = optional_table(&table, "remote_cache", ".weld.local.toml")?
        .map(parse_remote_cache)
        .transpose()?;
    let config = parse_config_sections(optional_table(&table, "config", ".weld.local.toml")?)?;
    Ok(LocalConfig {
        repos,
        remote_cache,
        config,
    })
}

fn expand_branch_target(target: &str, current: &str) -> String {
    if target == "*" {
        return current.to_string();
    }
    target.to_string()
}

fn parse_deps(table: Option<&BTreeMap<String, TomlValue>>) -> Result<BTreeMap<String, DepSpec>> {
    let Some(table) = table else {
        return Ok(BTreeMap::new());
    };
    let mut deps = BTreeMap::new();
    for (alias, spec_value) in table {
        let spec_table = spec_value
            .as_table()
            .ok_or_else(|| anyhow!("dependency '{alias}' must be a table"))?;
        deps.insert(alias.clone(), parse_dep_spec(alias, spec_table)?);
    }
    Ok(deps)
}

fn parse_dep_spec(alias: &str, table: &BTreeMap<String, TomlValue>) -> Result<DepSpec> {
    let git = optional_string(table, "git")?;
    let path = optional_string(table, "path")?;
    let subdir = optional_string(table, "subdir")?;
    let context = format!("[deps.{alias}]");
    match (git, path) {
        (Some(_), Some(_)) => bail!("dependency '{alias}' cannot specify both 'git' and 'path'"),
        (None, None) => bail!("dependency '{alias}' must specify either 'git' or 'path'"),
        (None, Some(path)) => {
            reject_unknown_keys(table, &["path", "subdir"], &context)?;
            Ok(DepSpec::Path { path, subdir })
        }
        (Some(url), None) => {
            reject_unknown_keys(
                table,
                &["git", "rev", "branch", "branches", "subdir"],
                &context,
            )?;
            let rev = optional_string(table, "rev")?;
            let branch = optional_string(table, "branch")?;
            let branches = table
                .get("branches")
                .map(|raw| parse_branch_policy(alias, raw))
                .transpose()?;
            if branch.is_some() && branches.is_some() {
                bail!("dependency '{alias}' cannot specify both 'branch' and 'branches'");
            }
            Ok(DepSpec::Git {
                url,
                rev,
                branch,
                branches,
                subdir,
            })
        }
    }
}

fn parse_branch_policy(alias: &str, raw: &TomlValue) -> Result<BranchPolicy> {
    let table = raw
        .as_table()
        .ok_or_else(|| anyhow!("dependency '{alias}' branches must be a table"))?;
    let mut rules = BTreeMap::new();
    let mut default = None;
    for (key, value) in table {
        let target = value
            .as_str()
            .ok_or_else(|| anyhow!("dependency '{alias}' branch rule '{key}' must be a string"))?;
        if key == "default" {
            if target == "*" {
                bail!("dependency '{alias}' branch policy default cannot be '*'");
            }
            default = Some(target.to_string());
        } else {
            rules.insert(key.clone(), target.to_string());
        }
    }
    Ok(BranchPolicy { rules, default })
}

fn parse_path_overrides(
    table: Option<&BTreeMap<String, TomlValue>>,
) -> Result<BTreeMap<String, PathOverride>> {
    let Some(table) = table else {
        return Ok(BTreeMap::new());
    };
    let mut repos = BTreeMap::new();
    for (alias, entry) in table {
        let entry_table = entry
            .as_table()
            .ok_or_else(|| anyhow!("repo override '{alias}' must be a table"))?;
        reject_unknown_keys(
            entry_table,
            &["path", "subdir"],
            &format!("[repos.{alias}]"),
        )?;
        repos.insert(
            alias.clone(),
            PathOverride {
                path: require_string(entry_table, "path")?,
                subdir: optional_string(entry_table, "subdir")?,
            },
        );
    }
    Ok(repos)
}

fn parse_remote_cache(table: &BTreeMap<String, TomlValue>) -> Result<RemoteCacheConfig> {
    reject_unknown_keys(table, &["address", "upload", "tls"], "[remote_cache]")?;
    let address = require_string(table, "address")?;
    let upload = optional_bool(table, "upload", "[remote_cache]")?.unwrap_or(false);
    let default_tls = address.starts_with("https://") || address.starts_with("grpcs://");
    let tls = optional_bool(table, "tls", "[remote_cache]")?.unwrap_or(default_tls);
    Ok(RemoteCacheConfig {
        address,
        upload,
        tls,
    })
}

fn parse_config_sections(
    sections: Option<&BTreeMap<String, TomlValue>>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let Some(sections) = sections else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (section, entry) in sections {
        let fields = entry
            .as_table()
            .ok_or_else(|| anyhow!("[config.{section}] must be a table"))?;
        let mut values = BTreeMap::new();
        for (key, field_value) in fields {
            values.insert(key.clone(), scalar_to_string(section, key, field_value)?);
        }
        out.insert(section.clone(), values);
    }
    Ok(out)
}

fn parse_string_list(table: &BTreeMap<String, TomlValue>, key: &str) -> Result<Vec<String>> {
    let Some(raw) = table.get(key) else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| anyhow!("'{key}' must be an array of strings"))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(ToString::to_string)
                .ok_or_else(|| anyhow!("'{key}' elements must be strings"))
        })
        .collect()
}

fn optional_table<'a>(
    table: &'a BTreeMap<String, TomlValue>,
    key: &str,
    context: &str,
) -> Result<Option<&'a BTreeMap<String, TomlValue>>> {
    let Some(raw) = table.get(key) else {
        return Ok(None);
    };
    raw.as_table()
        .map(Some)
        .ok_or_else(|| anyhow!("{context} field '{key}' must be a table"))
}

fn optional_bool(
    table: &BTreeMap<String, TomlValue>,
    key: &str,
    context: &str,
) -> Result<Option<bool>> {
    let Some(raw) = table.get(key) else {
        return Ok(None);
    };
    raw.as_bool()
        .map(Some)
        .ok_or_else(|| anyhow!("{context}.{key} must be a boolean"))
}

fn require_string(table: &BTreeMap<String, TomlValue>, key: &str) -> Result<String> {
    optional_string(table, key)?.ok_or_else(|| anyhow!("missing required string field '{key}'"))
}

fn optional_string(table: &BTreeMap<String, TomlValue>, key: &str) -> Result<Option<String>> {
    let Some(raw) = table.get(key) else {
        return Ok(None);
    };
    raw.as_str()
        .map(|text| Some(text.to_string()))
        .ok_or_else(|| anyhow!("field '{key}' must be a string"))
}

fn reject_unknown_keys(
    table: &BTreeMap<String, TomlValue>,
    allowed: &[&str],
    context: &str,
) -> Result<()> {
    for key in table.keys() {
        if !allowed.contains(&key.as_str()) {
            bail!("unknown key '{key}' in {context}");
        }
    }
    Ok(())
}

fn scalar_to_string(section: &str, key: &str, value: &TomlValue) -> Result<String> {
    match value {
        TomlValue::Str(text) => Ok(text.clone()),
        TomlValue::Int(num) => Ok(num.to_string()),
        TomlValue::Bool(flag) => Ok(flag.to_string()),
        _ => bail!("[config.{section}].{key} must be a scalar value"),
    }
}

fn quote_toml(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}
