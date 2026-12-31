use std::collections::HashSet;

use serde::Deserialize;
use serde::Serialize;

use crate::config::ConfigContext;
use crate::model::label::CanonicalLabel;

/// Registered toolchain declaration paired with its type plus execution and target constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainSpec {
    pub label: CanonicalLabel,
    pub toolchain_type: CanonicalLabel,
    pub exec_compatible_with: Vec<CanonicalLabel>,
    pub target_compatible_with: Vec<CanonicalLabel>,
}

/// Ordered toolchain registry (root -> direct -> transitive registration order).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainRegistry {
    entries: Vec<ToolchainSpec>,
    seen: HashSet<CanonicalLabel>,
}

impl ToolchainRegistry {
    /// Creates an empty toolchain registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a toolchain, preserving the earliest registration when labels repeat.
    pub fn register(&mut self, spec: ToolchainSpec) {
        if self.seen.insert(spec.label.clone()) {
            self.entries.push(spec);
        }
    }

    /// Registers multiple toolchains in priority order.
    pub fn extend(&mut self, specs: impl IntoIterator<Item = ToolchainSpec>) {
        for spec in specs {
            self.register(spec);
        }
    }

    /// Returns all compatible toolchain labels matching `toolchain_type` in priority order.
    pub fn resolve(
        &self,
        toolchain_type: &CanonicalLabel,
        config: &ConfigContext,
    ) -> Vec<&CanonicalLabel> {
        self.entries
            .iter()
            .filter(|spec| spec.toolchain_type == *toolchain_type && is_compatible(spec, config))
            .map(|spec| &spec.label)
            .collect()
    }

    /// Returns the highest-priority compatible toolchain label matching `toolchain_type`, if any.
    pub fn resolve_first(
        &self,
        toolchain_type: &CanonicalLabel,
        config: &ConfigContext,
    ) -> Option<&CanonicalLabel> {
        self.entries
            .iter()
            .find(|spec| spec.toolchain_type == *toolchain_type && is_compatible(spec, config))
            .map(|spec| &spec.label)
    }

    /// Returns all registered toolchains in registration order.
    pub fn entries(&self) -> &[ToolchainSpec] {
        &self.entries
    }
}

/// Returns true when `spec` satisfies `config`'s exec and target platform constraints.
pub fn is_compatible(spec: &ToolchainSpec, config: &ConfigContext) -> bool {
    let exec_ok = spec
        .exec_compatible_with
        .iter()
        .all(|constraint| config.exec_platform.constraints.contains(constraint));
    if !exec_ok {
        return false;
    }
    spec.target_compatible_with
        .iter()
        .all(|constraint| config.target_platform.constraints.contains(constraint))
}

#[cfg(test)]
#[path = "../../tests/unit_config.rs"]
mod tests;
