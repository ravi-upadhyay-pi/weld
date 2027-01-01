use std::fmt::Display;

pub mod action;
pub mod artifact;
pub mod decl;
pub mod key;
pub mod label;
pub mod policy;
pub mod provider;
pub mod report;

pub use action::ActionKind;
pub use action::ActionResultValue;
pub use action::ActionSpec;
pub use action::DeclaredOutput;
pub use action::DynamicSpec;
pub use action::MapSpec;
pub use action::WriteContent;
pub use artifact::ArtifactId;
pub use artifact::ArtifactValue;
pub use artifact::Digest;
pub use artifact::TreeEntry;
pub use artifact::TreeManifest;
pub use artifact::canonical_output_prefix;
pub use artifact::validate_manifest_symlinks;
pub use decl::AnalysisResult;
pub use decl::Baseline;
pub use decl::DirEntryInfo;
pub use decl::DirObservation;
pub use decl::Edge;
pub use decl::FileObservation;
pub use decl::MapDiscoverValue;
pub use decl::NodeRecord;
pub use decl::NodeState;
pub use decl::RawAttrValue;
pub use decl::RuleId;
pub use decl::SelectExpr;
pub use decl::TargetDecl;
pub use decl::TestCaseSpec;
pub use decl::Value;
pub use decl::Visibility;
pub use key::Key;
pub use key::KeyKind;
pub use label::CanonicalLabel;
pub use label::ConfigId;
pub use label::ConfiguredLabel;
pub use label::LabelRef;
pub use label::RepoId;
pub use label::TargetPattern;
pub use policy::CacheUploadScope;
pub use policy::CasRetention;
pub use policy::DEFAULT_DAEMON_MAX_NODES;
pub use policy::DEFAULT_STALE_CAS_DAYS;
pub use policy::MANIFEST_FILE;
pub use policy::PersistenceEvent;
pub use policy::PersistencePolicy;
pub use policy::PersistenceTrigger;
pub use policy::ResolvedStorageConfig;
pub use policy::SandboxMode;
pub use policy::StorageConfig;
pub use policy::UiMode;
pub use policy::WatcherMode;
pub use policy::parse_cache_upload_scope;
pub use policy::parse_cas_retention;
pub use policy::parse_persistence_policy;
pub use policy::parse_sandbox_mode;
pub use policy::parse_ui_mode;
pub use policy::parse_watcher_mode;
pub use policy::resolve_watcher_mode;
pub use provider::CanonicalProviderId;
pub use provider::CmdArgPart;
pub use provider::CmdArgsSpec;
pub use provider::JsonData;
pub use provider::ProviderMap;
pub use provider::ProviderValue;
pub use provider::TSet;
pub use provider::TSetNode;
pub use provider::TSetProjectionRef;
pub use provider::TraversalOrder;
pub use provider::compute_tset_node_id;
pub use report::ActionFailure;
pub use report::AqueryAction;
pub use report::BuiltOutput;
pub use report::CleanReport;
pub use report::CommandOutput;
pub use report::InstallKind;
pub use report::InstallReport;
pub use report::InstallSource;
pub use report::InstalledTool;
pub use report::LockChange;
pub use report::LockReport;
pub use report::Stats;
pub use report::TargetTestReport;
pub use report::TestCaseReport;
pub use report::TestOutcome;
pub use report::TestVerdict;

/// Persisted SQLite graph schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Evaluation and action semantics version; bump when invalidating cached graphs.
pub const SEMANTICS_VERSION: u32 = 1;

/// Formats a dependency cycle from the repeated entry back to itself.
pub fn format_cycle<T: Display>(stack: &[T], repeated: &T) -> String {
    let repeated_text = repeated.to_string();
    let start = stack
        .iter()
        .position(|item| item.to_string() == repeated_text)
        .unwrap_or(0);
    let mut parts: Vec<String> = stack[start..].iter().map(ToString::to_string).collect();
    parts.push(repeated_text);
    parts.join(" -> ")
}

#[cfg(test)]
#[path = "../../tests/unit_model.rs"]
mod tests;
