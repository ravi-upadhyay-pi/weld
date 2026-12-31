use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;

use crate::fs_util::hex_encode;
use crate::model::label::CanonicalLabel;
use crate::model::label::ConfiguredLabel;
use crate::model::label::RepoId;

/// Compact persisted category identifier stored in SQLite `nodes.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum KeyKind {
    SourceFile = 0,
    PackageDir = 1,
    RepoPackages = 2,
    ConfigValue = 3,
    HostFile = 4,
    BzlModule = 5,
    BuildPackage = 6,
    TargetDecl = 7,
    TargetAnalysis = 8,
    ActionExec = 9,
    ArtifactProjection = 10,
    MapDiscover = 11,
    MapItem = 12,
    DynamicPlan = 13,
    RepoToolchains = 14,
    RepoAlias = 15,
    BzlExport = 16,
}

impl KeyKind {
    /// Returns the human-readable kind name for diagnostics and formatting.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SourceFile => "source_file",
            Self::PackageDir => "package_dir",
            Self::RepoPackages => "repo_packages",
            Self::ConfigValue => "config_value",
            Self::HostFile => "host_file",
            Self::BzlModule => "bzl_module",
            Self::BuildPackage => "build_package",
            Self::TargetDecl => "target_decl",
            Self::TargetAnalysis => "target_analysis",
            Self::ActionExec => "action_exec",
            Self::ArtifactProjection => "artifact_projection",
            Self::MapDiscover => "map_discover",
            Self::MapItem => "map_item",
            Self::DynamicPlan => "dynamic_plan",
            Self::RepoToolchains => "repo_toolchains",
            Self::RepoAlias => "repo_alias",
            Self::BzlExport => "bzl_export",
        }
    }

    /// Converts this kind tag to its persisted SQLite integer representation.
    pub fn as_i64(self) -> i64 {
        self as i64
    }

    /// Parses a persisted SQLite integer kind tag back into a `KeyKind`.
    pub fn from_i64(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::SourceFile),
            1 => Some(Self::PackageDir),
            2 => Some(Self::RepoPackages),
            3 => Some(Self::ConfigValue),
            4 => Some(Self::HostFile),
            5 => Some(Self::BzlModule),
            6 => Some(Self::BuildPackage),
            7 => Some(Self::TargetDecl),
            8 => Some(Self::TargetAnalysis),
            9 => Some(Self::ActionExec),
            10 => Some(Self::ArtifactProjection),
            11 => Some(Self::MapDiscover),
            12 => Some(Self::MapItem),
            13 => Some(Self::DynamicPlan),
            14 => Some(Self::RepoToolchains),
            15 => Some(Self::RepoAlias),
            16 => Some(Self::BzlExport),
            _ => None,
        }
    }
}

/// Stable computation key persisted in the dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Key {
    SourceFile {
        repo: RepoId,
        path: String,
    },
    PackageDir {
        repo: RepoId,
        pkg: String,
    },
    RepoPackages {
        repo: RepoId,
    },
    ConfigValue {
        repo: Option<RepoId>,
        section: String,
        key: String,
    },
    HostFile {
        path: String,
    },
    BzlModule {
        repo: RepoId,
        path: String,
    },
    BuildPackage {
        repo: RepoId,
        pkg: String,
    },
    TargetDecl {
        label: CanonicalLabel,
    },
    TargetAnalysis {
        label: ConfiguredLabel,
    },
    ActionExec {
        owner: ConfiguredLabel,
        action_idx: u32,
    },
    ArtifactProjection {
        owner: ConfiguredLabel,
        action_idx: u32,
        output_short_path: String,
        sub_path: String,
    },
    MapDiscover {
        owner: ConfiguredLabel,
        map_name: String,
    },
    MapItem {
        owner: ConfiguredLabel,
        map_name: String,
        item_id: String,
    },
    DynamicPlan {
        owner: ConfiguredLabel,
        dynamic_idx: u32,
    },
    RepoToolchains,
    RepoAlias {
        repo: RepoId,
        alias: String,
    },
    BzlExport {
        repo: RepoId,
        path: String,
        symbol: String,
    },
}

impl Key {
    /// Returns the compact typed kind stored in SQLite for indexed lookups.
    pub fn kind_id(&self) -> KeyKind {
        match self {
            Self::SourceFile { .. } => KeyKind::SourceFile,
            Self::PackageDir { .. } => KeyKind::PackageDir,
            Self::RepoPackages { .. } => KeyKind::RepoPackages,
            Self::ConfigValue { .. } => KeyKind::ConfigValue,
            Self::HostFile { .. } => KeyKind::HostFile,
            Self::BzlModule { .. } => KeyKind::BzlModule,
            Self::BuildPackage { .. } => KeyKind::BuildPackage,
            Self::TargetDecl { .. } => KeyKind::TargetDecl,
            Self::TargetAnalysis { .. } => KeyKind::TargetAnalysis,
            Self::ActionExec { .. } => KeyKind::ActionExec,
            Self::ArtifactProjection { .. } => KeyKind::ArtifactProjection,
            Self::MapDiscover { .. } => KeyKind::MapDiscover,
            Self::MapItem { .. } => KeyKind::MapItem,
            Self::DynamicPlan { .. } => KeyKind::DynamicPlan,
            Self::RepoToolchains => KeyKind::RepoToolchains,
            Self::RepoAlias { .. } => KeyKind::RepoAlias,
            Self::BzlExport { .. } => KeyKind::BzlExport,
        }
    }

    /// Returns the human-readable type tag for this key.
    pub fn kind(&self) -> &'static str {
        self.kind_id().as_str()
    }

    /// Encodes this key into deterministic canonical `postcard` bytes for SQLite storage.
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).expect("key serialization is infallible")
    }

    /// Decodes persisted `postcard` bytes back into a typed `Key`.
    pub fn decode(raw: &[u8]) -> Result<Self> {
        postcard::from_bytes(raw).with_context(|| format!("decode graph key '{}'", hex_encode(raw)))
    }

    /// Formats a concise human-readable label for diagnostics and cycle traces.
    pub fn display_short(&self) -> String {
        match self {
            Self::SourceFile { repo, path } => format!("source:{repo}//{path}"),
            Self::PackageDir { repo, pkg } => format!("dir:{repo}//{pkg}"),
            Self::RepoPackages { repo } => format!("packages:{repo}//"),
            Self::ConfigValue {
                repo: Some(repo),
                section,
                key,
            } => format!("config:{repo}:{section}.{key}"),
            Self::ConfigValue {
                repo: None,
                section,
                key,
            } => format!("config:{section}.{key}"),
            Self::HostFile { path } => format!("host:{path}"),
            Self::BzlModule { repo, path } => format!("bzl:{repo}//{path}"),
            Self::BuildPackage { repo, pkg } => format!("build:{repo}//{pkg}"),
            Self::TargetDecl { label } => format!("decl:{label}"),
            Self::TargetAnalysis { label } => format!("analysis:{label}"),
            Self::ActionExec { owner, action_idx } => format!("action:{owner}#{action_idx}"),
            Self::ArtifactProjection {
                owner,
                action_idx,
                output_short_path,
                sub_path,
            } if sub_path.is_empty() => format!("proj:{owner}#{action_idx}:{output_short_path}"),
            Self::ArtifactProjection {
                owner,
                action_idx,
                output_short_path,
                sub_path,
            } => format!("proj:{owner}#{action_idx}:{output_short_path}/{sub_path}"),
            Self::MapDiscover { owner, map_name } => format!("map_discover:{owner}:{map_name}"),
            Self::MapItem {
                owner,
                map_name,
                item_id,
            } => format!("map_item:{owner}:{map_name}:{item_id}"),
            Self::DynamicPlan { owner, dynamic_idx } => format!("dynamic:{owner}#{dynamic_idx}"),
            Self::RepoToolchains => "repo_toolchains".to_string(),
            Self::RepoAlias { repo, alias } => format!("repo_alias:{repo}@{alias}"),
            Self::BzlExport { repo, path, symbol } => {
                format!("bzl_export:{repo}//{path}:{symbol}")
            }
        }
    }

    /// Formats encoded key bytes into a readable string, falling back to UTF-8 or hex for raw keys.
    pub fn display_encoded(raw: &[u8]) -> String {
        if let Ok(key) = postcard::from_bytes::<Self>(raw) {
            return key.display_short();
        }
        String::from_utf8(raw.to_vec()).unwrap_or_else(|_| hex_encode(raw))
    }
}
