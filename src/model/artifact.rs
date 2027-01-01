use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::convert::Infallible;
use std::hash::Hash;
use std::hash::Hasher;
use std::io;
use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Value as JsonValue;
use serde_json::json;
use sha2::Digest as Sha2Digest;
use sha2::Sha256;

use crate::fs_util::hex_encode;
use crate::fs_util::short_hash;
use crate::fs_util::validate_symlink_map;
use crate::model::label::ConfiguredLabel;
use crate::model::label::RepoId;
use crate::model::label::is_normalized_rel_path;
use crate::model::label::normalize_rel_path;

/// Content hash and byte length of a file or directory manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Digest {
    pub sha256: String,
    pub size_bytes: u64,
}

/// Stable identifier of a source, declared, or projected artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ArtifactId {
    Source {
        repo: RepoId,
        path: String,
        package: String,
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

impl ArtifactId {
    /// Constructs a projected artifact, flattening nested projections into a single subpath.
    pub fn projected(base: ArtifactId, sub_path: String) -> ArtifactId {
        match base {
            Self::Projected {
                base: inner,
                sub_path: prefix,
            } => Self::Projected {
                base: inner,
                sub_path: format!("{prefix}/{sub_path}"),
            },
            other => Self::Projected {
                base: Box::new(other),
                sub_path,
            },
        }
    }

    /// Computes the canonical repository- or output-tree-relative path for this artifact.
    pub fn canonical_rel_path(&self) -> String {
        match self {
            Self::Source { repo, path, .. } if repo.is_root() => path.clone(),
            Self::Source { repo, path, .. } => {
                format!("weld-out/ext/{}/{path}", short_hash(repo.as_str()))
            }
            Self::Declared {
                owner, short_path, ..
            } => format!("{}/{short_path}", canonical_output_prefix(owner)),
            Self::Projected { base, sub_path } => {
                format!("{}/{sub_path}", base.canonical_rel_path())
            }
        }
    }

    /// Returns the package-relative path for sources, output short path for declared artifacts,
    /// or projected subpath for projected artifacts.
    pub fn short_path(&self) -> &str {
        match self {
            Self::Source { path, package, .. } => source_short_path(path, package),
            Self::Declared { short_path, .. } => short_path.as_str(),
            Self::Projected { sub_path, .. } => sub_path.as_str(),
        }
    }

    /// Returns `(owner, short_path, is_dir)` for a declared artifact or the base of a projected one.
    pub fn base_declared(&self) -> Option<(&ConfiguredLabel, &str, bool)> {
        match self {
            Self::Declared {
                owner,
                short_path,
                is_dir,
                ..
            } => Some((owner, short_path.as_str(), *is_dir)),
            Self::Projected { base, .. } => base.base_declared(),
            Self::Source { .. } => None,
        }
    }

    /// Returns `(owner, action_idx, short_path, combined_sub_path)` for a declared or projected artifact.
    pub fn base_declared_with_subpath(&self) -> Option<(&ConfiguredLabel, u32, &str, String)> {
        match self {
            Self::Declared {
                owner,
                action_idx,
                short_path,
                ..
            } => Some((owner, *action_idx, short_path.as_str(), String::new())),
            Self::Projected { base, sub_path } => {
                let (owner, action_idx, short_path, prefix) = base.base_declared_with_subpath()?;
                let combined = if prefix.is_empty() {
                    sub_path.clone()
                } else {
                    format!("{prefix}/{sub_path}")
                };
                Some((owner, action_idx, short_path, combined))
            }
            Self::Source { .. } => None,
        }
    }

    /// Returns the comparison key ignoring non-identifying `Source::package` display metadata.
    fn identity_key(&self) -> ArtifactIdentityKey<'_> {
        match self {
            Self::Source { repo, path, .. } => ArtifactIdentityKey::Source(repo, path.as_str()),
            Self::Declared {
                owner,
                action_idx,
                short_path,
                is_dir,
            } => ArtifactIdentityKey::Declared(owner, *action_idx, short_path.as_str(), *is_dir),
            Self::Projected { base, sub_path } => {
                ArtifactIdentityKey::Projected(base, sub_path.as_str())
            }
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ArtifactIdentityKey<'a> {
    Source(&'a RepoId, &'a str),
    Declared(&'a ConfiguredLabel, u32, &'a str, bool),
    Projected(&'a ArtifactId, &'a str),
}

impl PartialEq for ArtifactId {
    fn eq(&self, other: &Self) -> bool {
        self.identity_key() == other.identity_key()
    }
}

impl Eq for ArtifactId {}

impl PartialOrd for ArtifactId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ArtifactId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.identity_key().cmp(&other.identity_key())
    }
}

impl Hash for ArtifactId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity_key().hash(state);
    }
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
#[derive(Debug, Clone, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TreeManifest {
    #[serde(with = "arc_entries")]
    pub entries: Arc<Vec<TreeEntry>>,
    pub tree_digest: Digest,
}

impl PartialEq for TreeManifest {
    fn eq(&self, other: &Self) -> bool {
        self.tree_digest == other.tree_digest
            && (Arc::ptr_eq(&self.entries, &other.entries) || self.entries == other.entries)
    }
}

impl TreeManifest {
    /// Sorts entries stably by `rel_path`, validates canonical paths, rejects duplicates and prefix
    /// collisions, and streams the entries into a SHA-256 digest.
    pub fn from_entries(mut entries: Vec<TreeEntry>) -> Result<Self> {
        entries.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
        let mut files = HashSet::with_capacity(entries.len());
        for entry in &entries {
            if !is_normalized_rel_path(&entry.rel_path) {
                bail!("non-canonical tree manifest entry '{}'", entry.rel_path);
            }
            if !files.insert(entry.rel_path.as_str()) {
                bail!("duplicate tree manifest entry '{}'", entry.rel_path);
            }
            let mut cursor = entry.rel_path.as_str();
            while let Some((prefix, _)) = cursor.rsplit_once('/') {
                if files.contains(prefix) {
                    bail!(
                        "tree manifest entry '{}' collides with file '{prefix}'",
                        entry.rel_path
                    );
                }
                cursor = prefix;
            }
        }
        validate_manifest_symlinks(&entries)?;
        let mut hasher = Sha256Writer(Sha256::new());
        serde_json::to_writer(&mut hasher, &entries).expect("tree entries serialize cleanly");
        let size_bytes = entries.iter().fold(0u64, |acc, entry| {
            acc.saturating_add(entry.digest.size_bytes)
        });
        let tree_digest = Digest {
            sha256: hex_encode(&hasher.0.finalize()),
            size_bytes,
        };
        Ok(Self {
            entries: Arc::new(entries),
            tree_digest,
        })
    }
}

/// Materialized content identity produced by an action output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtifactValue {
    File { digest: Digest, executable: bool },
    Directory { manifest: TreeManifest },
}

impl ArtifactValue {
    /// Returns a compact content-addressed summary suitable for action and test digests.
    pub fn digest_summary(&self) -> JsonValue {
        match self {
            Self::File { digest, executable } => json!({
                "kind": "file",
                "digest": digest,
                "executable": executable,
            }),
            Self::Directory { manifest } => json!({
                "kind": "directory",
                "tree_digest": &manifest.tree_digest,
            }),
        }
    }

    /// Compares observable artifact content and mode, ignoring non-semantic metadata.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        self == other
    }

    /// Appends every non-symlink file digest referenced by this artifact value.
    pub fn collect_file_digests(&self, out: &mut Vec<Digest>) {
        let _ = self.try_for_each_file_digest::<Infallible>(|digest| {
            out.push(digest.clone());
            Ok(())
        });
    }

    /// Visits every non-symlink file digest referenced by this artifact value, stopping on error.
    pub fn try_for_each_file_digest<'a, E>(
        &'a self,
        mut visit: impl FnMut(&'a Digest) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::File { digest, .. } => visit(digest),
            Self::Directory { manifest } => {
                for entry in manifest.entries.iter() {
                    if entry.symlink_target.is_none() {
                        visit(&entry.digest)?;
                    }
                }
                Ok(())
            }
        }
    }
}

pub(crate) const GEN_OUTPUT_PREFIX: &str = "weld-out/gen/";

/// Returns the canonical `weld-out/gen/<cfg>/<owner>` prefix for a target's declared outputs.
pub fn canonical_output_prefix(owner: &ConfiguredLabel) -> String {
    format!(
        "{GEN_OUTPUT_PREFIX}{}/{}",
        short_hash(owner.config.as_str()),
        owner.target.out_rel_dir()
    )
}

/// Strips a canonical `weld-out/gen/<cfg>/<repo_hash>/<depth>/<pkg>/<target>/` prefix.
pub(crate) fn strip_canonical_output_prefix(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(GEN_OUTPUT_PREFIX)?;
    let mut parts = rest.splitn(4, '/');
    let _cfg = parts.next()?;
    let _repo_hash = parts.next()?;
    let depth: usize = parts.next()?.parse().ok()?;
    let mut tail = parts.next()?;
    for _ in 0..depth.max(1) + 1 {
        let (_, after) = tail.split_once('/')?;
        tail = after;
    }
    (!tail.is_empty()).then_some(tail)
}

/// Validates every symlink and chained symlink traversal inside a directory manifest.
pub fn validate_manifest_symlinks(entries: &[TreeEntry]) -> Result<()> {
    let mut symlinks = BTreeMap::new();
    for entry in entries {
        if let Some(target) = &entry.symlink_target {
            let rel = normalize_rel_path(&entry.rel_path)?;
            if symlinks.insert(rel, target.clone()).is_some() {
                bail!("duplicate symlink entry '{}'", entry.rel_path);
            }
        }
    }
    validate_symlink_map(&symlinks)
}

struct Sha256Writer(Sha256);

impl Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

mod arc_entries {
    use super::Arc;
    use super::Deserialize;
    use super::Deserializer;
    use super::Serialize;
    use super::Serializer;
    use super::TreeEntry;

    pub fn serialize<S: Serializer>(
        entries: &Arc<Vec<TreeEntry>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        entries.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<Vec<TreeEntry>>, D::Error> {
        Vec::<TreeEntry>::deserialize(deserializer).map(Arc::new)
    }
}

fn source_short_path<'a>(path: &'a str, package: &str) -> &'a str {
    if package.is_empty() {
        return path;
    }
    path.strip_prefix(package)
        .and_then(|tail| tail.strip_prefix('/'))
        .unwrap_or(path)
}
