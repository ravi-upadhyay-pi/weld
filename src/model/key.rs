use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;

use crate::model::label::CanonicalLabel;
use crate::model::label::ConfiguredLabel;
use crate::model::label::RepoId;

/// Stable computation key persisted in the dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum Key {
    SourceFile {
        #[serde(rename = "r")]
        repo: RepoId,
        #[serde(rename = "p")]
        path: String,
    },
    PackageDir {
        #[serde(rename = "r")]
        repo: RepoId,
        #[serde(rename = "p")]
        pkg: String,
    },
    RepoPackages {
        #[serde(rename = "r")]
        repo: RepoId,
    },
    ConfigValue {
        #[serde(rename = "s")]
        section: String,
        #[serde(rename = "n")]
        key: String,
    },
    HostFile {
        #[serde(rename = "p")]
        path: String,
    },
    BzlModule {
        #[serde(rename = "r")]
        repo: RepoId,
        #[serde(rename = "p")]
        path: String,
    },
    BuildPackage {
        #[serde(rename = "r")]
        repo: RepoId,
        #[serde(rename = "p")]
        pkg: String,
    },
    TargetDecl {
        #[serde(rename = "l")]
        label: CanonicalLabel,
    },
    TargetAnalysis {
        #[serde(rename = "l")]
        label: ConfiguredLabel,
    },
    ActionExec {
        #[serde(rename = "o")]
        owner: ConfiguredLabel,
        #[serde(rename = "a")]
        action_idx: u32,
    },
    ArtifactProjection {
        #[serde(rename = "o")]
        owner: ConfiguredLabel,
        #[serde(rename = "a")]
        action_idx: u32,
        #[serde(rename = "p")]
        output_short_path: String,
        #[serde(rename = "s")]
        sub_path: String,
    },
    MapDiscover {
        #[serde(rename = "o")]
        owner: ConfiguredLabel,
        #[serde(rename = "m")]
        map_name: String,
    },
    MapItem {
        #[serde(rename = "o")]
        owner: ConfiguredLabel,
        #[serde(rename = "m")]
        map_name: String,
        #[serde(rename = "i")]
        item_id: String,
    },
    DynamicPlan {
        #[serde(rename = "o")]
        owner: ConfiguredLabel,
        #[serde(rename = "d")]
        dynamic_idx: u32,
    },
}

impl Key {
    /// Returns the short type tag stored in SQLite for indexed lookups.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SourceFile { .. } => "source_file",
            Self::PackageDir { .. } => "package_dir",
            Self::RepoPackages { .. } => "repo_packages",
            Self::ConfigValue { .. } => "config_value",
            Self::HostFile { .. } => "host_file",
            Self::BzlModule { .. } => "bzl_module",
            Self::BuildPackage { .. } => "build_package",
            Self::TargetDecl { .. } => "target_decl",
            Self::TargetAnalysis { .. } => "target_analysis",
            Self::ActionExec { .. } => "action_exec",
            Self::ArtifactProjection { .. } => "artifact_projection",
            Self::MapDiscover { .. } => "map_discover",
            Self::MapItem { .. } => "map_item",
            Self::DynamicPlan { .. } => "dynamic_plan",
        }
    }

    /// Encodes this key into a deterministic, canonical SQLite primary key string.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("key serialization is infallible")
    }

    /// Decodes a persisted SQLite key string back into a typed `Key`.
    pub fn decode(raw: &str) -> Result<Self> {
        serde_json::from_str(raw).with_context(|| format!("decode graph key '{raw}'"))
    }
}
