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

/// Deterministic identifier representing a resolved build configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigId(pub String);

/// Supported operating systems for host and platform specifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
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
    #[serde(with = "config_map_serde")]
    pub values: BTreeMap<(String, String), String>,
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
}

impl HostInfo {
    /// Detects the host OS and CPU architecture at runtime.
    pub fn detect() -> Self {
        Self {
            os: Os::current(),
            arch: Arch::current(),
        }
    }

    /// Converts host identity into a platform spec with no extra constraints.
    pub fn into_platform(self) -> PlatformSpec {
        PlatformSpec {
            os: self.os,
            arch: self.arch,
            constraints: BTreeSet::new(),
        }
    }
}

impl ConfigContext {
    /// Builds a configuration context from explicit exec/target platforms and config values.
    pub fn new(
        exec_platform: PlatformSpec,
        target_platform: PlatformSpec,
        values: BTreeMap<(String, String), String>,
    ) -> Self {
        Self {
            exec_platform,
            target_platform,
            values,
        }
    }

    /// Builds a host-matched configuration context with the supplied `[config]` values.
    pub fn from_host_and_values(values: BTreeMap<(String, String), String>) -> Self {
        let host = HostInfo::detect().into_platform();
        Self::new(host.clone(), host, values)
    }

    /// Returns a copy with CLI `(section, key, value)` overrides applied.
    pub fn with_overrides(&self, overrides: &[(String, String, String)]) -> Self {
        let mut next = self.clone();
        for (section, key, value) in overrides {
            next.values
                .insert((section.clone(), key.clone()), value.clone());
        }
        next
    }

    /// Looks up a configuration value by `(section, key)`.
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.values
            .get(&(section.to_string(), key.to_string()))
            .map(String::as_str)
    }

    /// Computes a deterministic hash-based `ConfigId` covering platforms and sorted values.
    pub fn config_id(&self) -> ConfigId {
        let encoded = serde_json::to_vec(self).expect("config context serialization is infallible");
        ConfigId(sha256_bytes(&encoded))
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

pub(crate) mod config_map_serde {
    use std::collections::BTreeMap;
    use std::result::Result as StdResult;

    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serialize;
    use serde::Serializer;

    pub fn serialize<S: Serializer>(
        values: &BTreeMap<(String, String), String>,
        serializer: S,
    ) -> StdResult<S::Ok, S::Error> {
        let mut nested: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
        for ((section, key), value) in values {
            nested
                .entry(section.as_str())
                .or_default()
                .insert(key.as_str(), value.as_str());
        }
        nested.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> StdResult<BTreeMap<(String, String), String>, D::Error> {
        let nested = BTreeMap::<String, BTreeMap<String, String>>::deserialize(deserializer)?;
        let mut flat = BTreeMap::new();
        for (section, entries) in nested {
            for (key, value) in entries {
                flat.insert((section.clone(), key), value);
            }
        }
        Ok(flat)
    }
}
