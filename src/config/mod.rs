pub mod select;
pub mod toolchain;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::fs_util::sha256_bytes;
use crate::model::label::CanonicalLabel;
use crate::model::label::RepoId;

/// Nested `[section][key] -> value` configuration map.
pub type ConfigValues = BTreeMap<String, BTreeMap<String, String>>;

const CONFIG_ID_HEX_LEN: usize = 16;

/// Deterministic identifier representing a resolved build configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigId(pub String);

/// Supported operating systems for host and platform specifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
    #[serde(rename = "macos")]
    MacOs,
    Windows,
}

/// Supported CPU architectures for host and platform specifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    X86_64,
    Aarch64,
}

/// Detected host machine operating system and architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub os: Os,
    pub arch: Arch,
}

/// Execution or target platform description paired with active constraint labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSpec {
    pub os: Os,
    pub arch: Arch,
    pub constraints: BTreeSet<CanonicalLabel>,
}

/// Full configuration context passed into analysis, `select()`, and toolchain resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigContext {
    pub exec_platform: PlatformSpec,
    pub target_platform: PlatformSpec,
    pub values: ConfigValues,
}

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

impl Os {
    /// Returns the operating system of the running binary.
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            return Self::MacOs;
        }
        if cfg!(target_os = "windows") {
            return Self::Windows;
        }
        Self::Linux
    }

    /// Returns the canonical lowercase name of this OS.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::Windows => "windows",
        }
    }
}

impl Arch {
    /// Returns the CPU architecture of the running binary.
    pub fn current() -> Self {
        if cfg!(target_arch = "aarch64") {
            return Self::Aarch64;
        }
        Self::X86_64
    }

    /// Returns the canonical lowercase name of this architecture.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// Returns the canonical `@weld//cpu:*` constraint name for this architecture.
    pub fn constraint_name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "arm64",
        }
    }
}

impl HostInfo {
    /// Detects the host OS and CPU architecture at runtime.
    pub fn detect() -> Self {
        Self {
            os: Os::current(),
            arch: Arch::current(),
        }
    }

    /// Converts host identity into a platform spec populated with canonical `@weld//os:*` and `@weld//cpu:*` constraints.
    pub fn into_platform(self) -> PlatformSpec {
        let weld_repo = RepoId("weld".to_string());
        let mut constraints = BTreeSet::new();
        constraints.insert(CanonicalLabel {
            repo: weld_repo.clone(),
            package: "os".to_string(),
            name: self.os.as_str().to_string(),
        });
        constraints.insert(CanonicalLabel {
            repo: weld_repo,
            package: "cpu".to_string(),
            name: self.arch.constraint_name().to_string(),
        });
        PlatformSpec {
            os: self.os,
            arch: self.arch,
            constraints,
        }
    }
}

impl ConfigContext {
    /// Builds a configuration context from explicit exec/target platforms and config values.
    pub fn new(
        exec_platform: PlatformSpec,
        target_platform: PlatformSpec,
        values: ConfigValues,
    ) -> Self {
        Self {
            exec_platform,
            target_platform,
            values,
        }
    }

    /// Builds a host-matched configuration context with the supplied `[config]` values.
    pub fn from_host_and_values(values: ConfigValues) -> Self {
        let host = HostInfo::detect().into_platform();
        Self::new(host.clone(), host, values)
    }

    /// Returns an execution-configured context (identical to `self` when exec matches target).
    pub fn for_exec(&self) -> Self {
        if self.exec_platform == self.target_platform {
            return self.clone();
        }
        Self::new(
            self.exec_platform.clone(),
            self.exec_platform.clone(),
            self.values.clone(),
        )
    }

    /// Returns a copy with CLI `(section, key, value)` overrides applied.
    pub fn with_overrides(&self, overrides: &[(String, String, String)]) -> Self {
        let mut next = self.clone();
        for (section, key, value) in overrides {
            next.values
                .entry(section.clone())
                .or_default()
                .insert(key.clone(), value.clone());
        }
        next
    }

    /// Looks up a configuration value by `(section, key)` without allocating.
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.values
            .get(section)
            .and_then(|entries| entries.get(key))
            .map(String::as_str)
    }

    /// Computes a deterministic 16-hex-char `ConfigId` covering execution and target platforms only.
    pub fn config_id(&self) -> ConfigId {
        let encoded = postcard::to_allocvec(&(&self.exec_platform, &self.target_platform))
            .expect("platform spec serialization is infallible");
        ConfigId(sha256_bytes(&encoded)[..CONFIG_ID_HEX_LEN].to_string())
    }

    /// Parses a CLI override string of the form `section.key=value`.
    pub fn parse_override(raw: &str) -> Result<(String, String, String)> {
        let (full_key, value) = raw
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| {
                anyhow!("invalid config override '{raw}': expected 'section.key=value'")
            })?;
        let (section, key) = full_key
            .split_once('.')
            .filter(|(s, k)| !s.is_empty() && !k.is_empty())
            .ok_or_else(|| anyhow!("invalid config key '{full_key}': expected 'section.key'"))?;
        if key.contains('.') {
            bail!("invalid config key '{full_key}': expected single 'section.key'");
        }
        Ok((section.to_string(), key.to_string(), value.to_string()))
    }
}
