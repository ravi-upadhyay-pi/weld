use std::collections::BTreeMap;

use serde::Deserialize;
use serde::Serialize;

use crate::model::artifact::ArtifactId;
use crate::model::artifact::ArtifactValue;
use crate::model::artifact::Digest;
use crate::model::label::RepoId;
use crate::model::provider::CmdArgsSpec;
use crate::model::provider::ProviderValue;

/// Single declared action produced during target analysis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionSpec {
    pub idx: u32,
    pub category: String,
    pub identifier: String,
    pub outputs: Vec<DeclaredOutput>,
    pub kind: ActionKind,
}

/// Output path declared by an action relative to the owner's output directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredOutput {
    pub short_path: String,
    pub is_dir: bool,
}

/// Payload for `ActionKind::Write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriteContent {
    Text(String),
    CmdArgs(CmdArgsSpec),
}

/// Concrete execution strategy for an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionKind {
    Run {
        cmd: CmdArgsSpec,
        env: BTreeMap<String, CmdArgsSpec>,
        cwd: Option<ArtifactId>,
        local_only: bool,
        allow_cache_upload: bool,
    },
    Write {
        output_idx: u32,
        content: WriteContent,
        executable: bool,
        with_inputs: bool,
    },
    WriteJson {
        output_idx: u32,
        value: String,
        inputs: Vec<ArtifactId>,
        pretty: bool,
    },
    CopyFile {
        src: ArtifactId,
        output_idx: u32,
    },
    SymlinkedDir {
        entries: BTreeMap<String, ArtifactId>,
        output_idx: u32,
    },
    CopiedDir {
        entries: BTreeMap<String, ArtifactId>,
        output_idx: u32,
    },
    FilteredDir {
        src_dir: ArtifactId,
        subdir: String,
        include: Vec<String>,
        exclude: Vec<String>,
        output_idx: u32,
    },
    MergedDir {
        dirs: Vec<ArtifactId>,
        exclude: Vec<String>,
        output_idx: u32,
    },
    DownloadFile {
        urls: Vec<String>,
        sha256: String,
        size_bytes: Option<u64>,
        executable: bool,
        output_idx: u32,
    },
    ExtractArchive {
        archive: ArtifactId,
        strip_prefix: String,
        format: Option<String>,
        output_idx: u32,
    },
}

impl ActionKind {
    /// Returns true when action results should be looked up and stored in the local action cache.
    pub fn uses_local_action_cache(&self) -> bool {
        matches!(
            self,
            Self::Run { .. } | Self::DownloadFile { .. } | Self::ExtractArchive { .. }
        )
    }

    /// Returns true when action results should be looked up and stored in remote action caches.
    pub fn uses_remote_action_cache(&self) -> bool {
        matches!(self, Self::Run { .. })
    }

    /// Returns true when executing this action requires an isolated temporary sandbox directory.
    pub fn needs_sandbox(&self) -> bool {
        matches!(self, Self::Run { .. } | Self::DownloadFile { .. })
    }

    /// Returns true when executing this action reads input file bytes directly.
    pub fn needs_input_bytes(&self) -> bool {
        matches!(self, Self::Run { .. } | Self::ExtractArchive { .. })
    }

    /// Returns true when this action forwards input artifact digests without reading their bytes.
    pub fn forwards_input_blobs(&self) -> bool {
        matches!(
            self,
            Self::CopyFile { .. }
                | Self::SymlinkedDir { .. }
                | Self::CopiedDir { .. }
                | Self::FilteredDir { .. }
                | Self::MergedDir { .. }
        )
    }

    /// Appends every `TSet` root ID referenced by this action's command lines or write payload.
    pub fn collect_tset_ids(&self, out: &mut Vec<String>) {
        match self {
            Self::Run { cmd, env, .. } => {
                cmd.collect_tset_ids(out);
                for env_spec in env.values() {
                    env_spec.collect_tset_ids(out);
                }
            }
            Self::Write {
                content: WriteContent::CmdArgs(spec),
                ..
            } => spec.collect_tset_ids(out),
            _ => {}
        }
    }
}

/// Keyed incremental map specification emitted by `ctx.actions.map`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapSpec {
    pub map_name: String,
    pub discover_cmd: CmdArgsSpec,
    pub run_cmd: CmdArgsSpec,
    pub env: BTreeMap<String, CmdArgsSpec>,
    pub inputs: Vec<ArtifactId>,
    pub fingerprint_covered_inputs: Vec<ArtifactId>,
    pub batch: bool,
    pub max_batch_size: usize,
    pub is_test: bool,
}

/// Deferred dynamic-output callback emitted by `ctx.actions.dynamic_output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicSpec {
    pub dynamic_idx: u32,
    pub inputs: Vec<ArtifactId>,
    pub outputs: Vec<DeclaredOutput>,
    pub output_action_indices: BTreeMap<String, u32>,
    pub callback_id: String,
    pub bzl_path: String,
    pub repo: RepoId,
    pub captured_args: BTreeMap<String, ProviderValue>,
}

/// Stored execution result for a single action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResultValue {
    pub action_digest: String,
    pub outputs: BTreeMap<String, ArtifactValue>,
    pub duration_ms: u64,
}

impl ActionResultValue {
    /// Compares observable outputs, allowing early cutoff when action digest changes but bytes match.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        self.outputs.len() == other.outputs.len()
            && self
                .outputs
                .iter()
                .zip(other.outputs.iter())
                .all(|((lk, lv), (rk, rv))| lk == rk && lv.semantic_eq(rv))
    }

    /// Collects every non-symlink file digest referenced by this result's outputs.
    pub fn referenced_file_digests(&self) -> Vec<Digest> {
        let mut digests = Vec::new();
        for value in self.outputs.values() {
            value.collect_file_digests(&mut digests);
        }
        digests
    }
}
