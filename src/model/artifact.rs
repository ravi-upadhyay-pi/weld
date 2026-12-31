use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::fs_util::sha256_bytes;
use crate::fs_util::short_hash;
use crate::model::label::ConfiguredLabel;
use crate::model::label::RepoId;

/// Content hash and byte length of a file or directory manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Digest {
    pub sha256: String,
    pub size_bytes: u64,
}

/// Stable identifier of a source, declared, or projected artifact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArtifactId {
    Source {
        repo: RepoId,
        path: String,
    },
    Declared {
        owner: ConfiguredLabel,
        action_idx: u32,
        short_path: String,
        is_dir: bool,
    },
    Projected {
        base: Box<ArtifactId>,
        sub_path: String,
    },
}

/// Single entry inside a declared directory artifact manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TreeEntry {
    pub rel_path: String,
    pub digest: Digest,
    pub executable: bool,
    pub symlink_target: Option<String>,
}

/// Deterministic, path-sorted manifest describing a directory artifact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TreeManifest {
    pub entries: Vec<TreeEntry>,
    pub tree_digest: Digest,
}

/// Materialized content identity produced by an action output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArtifactValue {
    File { digest: Digest, executable: bool },
    Directory { manifest: TreeManifest },
}

impl ArtifactId {
    /// Computes the canonical repository- or output-tree-relative path for this artifact.
    pub fn canonical_rel_path(&self) -> String {
        match self {
            Self::Source { repo, path } if repo.is_root() => path.clone(),
            Self::Source { repo, path } => {
                format!("weld-out/ext/{}/{path}", short_hash(repo.as_str()))
            }
            Self::Declared {
                owner, short_path, ..
            } => {
                let cfg_hash = short_hash(owner.config.as_str());
                format!(
                    "weld-out/gen/{cfg_hash}/{}/{short_path}",
                    owner.target.out_rel_dir()
                )
            }
            Self::Projected { base, sub_path } => {
                format!("{}/{sub_path}", base.canonical_rel_path())
            }
        }
    }
}

impl TreeManifest {
    /// Sorts entries stably by `rel_path`, rejects duplicates, and computes the aggregate digest.
    pub fn from_entries(mut entries: Vec<TreeEntry>) -> Result<Self> {
        entries.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
        if let Some(pair) = entries
            .windows(2)
            .find(|pair| pair[0].rel_path == pair[1].rel_path)
        {
            bail!("duplicate tree manifest entry '{}'", pair[0].rel_path);
        }
        let canonical = serde_json::to_vec(&entries).expect("tree entries serialize cleanly");
        let size_bytes = entries.iter().fold(0u64, |acc, entry| {
            acc.saturating_add(entry.digest.size_bytes)
        });
        let tree_digest = Digest {
            sha256: sha256_bytes(&canonical),
            size_bytes,
        };
        Ok(Self {
            entries,
            tree_digest,
        })
    }
}

impl ArtifactValue {
    /// Compares observable artifact content and mode, ignoring non-semantic metadata.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        self == other
    }
}
