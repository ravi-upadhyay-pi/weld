use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Result;

use crate::config::select::DEFAULT_SELECT_KEY;
use crate::engine::CommandSession;
use crate::engine::action_dag::artifact_action_node;
use crate::engine::action_dag::collect_kind_inputs;
use crate::engine::analysis::WELD_VIRTUAL_REPO;
use crate::engine::analysis::hydrate::is_label_like;
use crate::engine::exec_action::collect_with_inputs_artifacts;
use crate::engine::scheduler::CallStack;
use crate::model::ActionKind;
use crate::model::AqueryAction;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::ConfiguredLabel;
use crate::model::Key;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::SelectExpr;
use crate::model::TSetNode;
use crate::model::TargetDecl;
use crate::model::Value;
use crate::model::label::scan_embedded_locations;

pub(super) type ActionKey = (ConfiguredLabel, u32);

/// Collects all nodes reachable from `roots` within `max_depth` forward dependency hops.
pub(super) fn bfs_deps<N: Ord + Clone>(
    roots: &BTreeSet<N>,
    max_depth: Option<usize>,
    mut direct_deps: impl FnMut(&N) -> Result<BTreeSet<N>>,
) -> Result<BTreeSet<N>> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for root in roots {
        if visited.insert(root.clone()) {
            queue.push_back((root.clone(), 0usize));
        }
    }
    while let Some((node, depth)) = queue.pop_front() {
        if max_depth.is_some_and(|limit| depth >= limit) {
            continue;
        }
        for dep in direct_deps(&node)? {
            if visited.insert(dep.clone()) {
                queue.push_back((dep, depth + 1));
            }
        }
    }
    Ok(visited)
}

/// Collects all nodes in `universe` that transitively depend on `targets` within `max_depth` hops.
pub(super) fn bfs_rdeps<N: Ord + Clone>(
    universe: &BTreeSet<N>,
    targets: &BTreeSet<N>,
    max_depth: Option<usize>,
    mut direct_deps: impl FnMut(&N) -> Result<BTreeSet<N>>,
) -> Result<BTreeSet<N>> {
    let mut reverse: BTreeMap<N, Vec<N>> = BTreeMap::new();
    let _ = bfs_deps(universe, None, |node| {
        let deps = direct_deps(node)?;
        for dep in &deps {
            reverse.entry(dep.clone()).or_default().push(node.clone());
        }
        Ok(deps)
    })?;
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for target in targets {
        if visited.insert(target.clone()) {
            queue.push_back((target.clone(), 0usize));
        }
    }
    let mut matched = BTreeSet::new();
    while let Some((node, depth)) = queue.pop_front() {
        if universe.contains(&node) {
            matched.insert(node.clone());
        }
        if max_depth.is_some_and(|limit| depth >= limit) {
            continue;
        }
        if let Some(consumers) = reverse.get(&node) {
            for consumer in consumers {
                if visited.insert(consumer.clone()) {
                    queue.push_back((consumer.clone(), depth + 1));
                }
            }
        }
    }
    Ok(matched)
}

pub(super) fn expand_compatible_targets(
    session: &CommandSession<'_>,
    patterns: &[String],
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<BTreeSet<ConfiguredLabel>> {
    let config_id = session.target_config_id();
    let expanded = session.expand_patterns(patterns, current_repo, current_pkg, stack)?;
    let mut configured_set = BTreeSet::new();
    for (label, _) in expanded {
        let configured = ConfiguredLabel {
            target: label,
            config: config_id.clone(),
        };
        let (analysis, _) = session.demand_target_analysis(&configured, stack)?;
        if !analysis.incompatible {
            configured_set.insert(configured);
        }
    }
    Ok(configured_set)
}

pub(super) fn direct_configured_deps(
    session: &CommandSession<'_>,
    configured: &ConfiguredLabel,
    stack: &CallStack,
) -> Result<BTreeSet<ConfiguredLabel>> {
    if configured.target.repo.as_str() == WELD_VIRTUAL_REPO {
        return Ok(BTreeSet::new());
    }
    let (analysis, rec) = session.demand_target_analysis(configured, stack)?;
    if analysis.incompatible {
        return Ok(BTreeSet::new());
    }
    let edges = session.store.get_forward_edges(&rec.key)?;
    let mut deps = BTreeSet::new();
    for edge in edges.iter() {
        let Ok(Key::TargetAnalysis { label }) = Key::decode(&edge.dep_key) else {
            continue;
        };
        if label.target.repo.as_str() == WELD_VIRTUAL_REPO {
            continue;
        }
        let (dep_analysis, _) = session.demand_target_analysis(&label, stack)?;
        if !dep_analysis.incompatible {
            deps.insert(label);
        }
    }
    Ok(deps)
}

pub(super) fn collect_target_actions(
    session: &CommandSession<'_>,
    targets: &BTreeSet<ConfiguredLabel>,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<BTreeSet<ActionKey>> {
    let mut keys = BTreeSet::new();
    for configured in targets {
        keys.extend(index_target_actions(session, configured, stack, index)?);
    }
    Ok(keys)
}

pub(super) fn direct_action_deps(
    session: &CommandSession<'_>,
    key: &ActionKey,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<BTreeSet<ActionKey>> {
    let (analysis, _) = session.demand_target_analysis(&key.0, stack)?;
    let Ok(pos) = analysis
        .actions
        .binary_search_by_key(&key.1, |item| item.idx)
    else {
        return Ok(BTreeSet::new());
    };
    let resolve_tset = |id: &str| session.store.get_tset_node(id).ok().flatten();
    let mut raw_inputs = Vec::new();
    collect_action_inputs_transitive(
        session,
        &analysis.actions[pos].kind,
        stack,
        &resolve_tset,
        &mut raw_inputs,
    )?;
    let mut deps = BTreeSet::new();
    let mut checked_owners = BTreeSet::new();
    for id in raw_inputs {
        let Some(dep_key) = artifact_action_node(&id) else {
            continue;
        };
        if !index.contains_key(&dep_key) && checked_owners.insert(dep_key.0.clone()) {
            index_target_actions(session, &dep_key.0, stack, index)?;
        }
        if index.contains_key(&dep_key) {
            deps.insert(dep_key);
        }
    }
    Ok(deps)
}

pub(super) fn direct_uquery_deps(
    session: &CommandSession<'_>,
    label: &CanonicalLabel,
    stack: &CallStack,
) -> Result<BTreeSet<CanonicalLabel>> {
    if label.repo.as_str() == WELD_VIRTUAL_REPO {
        return Ok(BTreeSet::new());
    }
    let (decl, _) = session.demand_target_decl(label, stack)?;
    Ok(direct_declared_deps(session, &decl))
}

fn index_target_actions(
    session: &CommandSession<'_>,
    configured: &ConfiguredLabel,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<Vec<ActionKey>> {
    let (analysis, _) = session.demand_target_analysis(configured, stack)?;
    if analysis.incompatible {
        return Ok(Vec::new());
    }
    let resolve_tset = |id: &str| session.store.get_tset_node(id).ok().flatten();
    let owner_label = configured.target.canonical();
    let mut out = Vec::with_capacity(analysis.actions.len());
    for action in &analysis.actions {
        let key = (configured.clone(), action.idx);
        out.push(key.clone());
        if index.contains_key(&key) {
            continue;
        }
        let mut raw_inputs = Vec::new();
        collect_action_inputs_transitive(
            session,
            &action.kind,
            stack,
            &resolve_tset,
            &mut raw_inputs,
        )?;
        let inputs: Vec<String> = raw_inputs
            .iter()
            .map(|id| id.canonical_rel_path())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let outputs: Vec<String> = action
            .outputs
            .iter()
            .map(|decl| decl.short_path.clone())
            .collect();
        index.insert(
            key,
            AqueryAction {
                owner: owner_label.clone(),
                action_idx: action.idx,
                category: action.category.clone(),
                identifier: action.identifier.clone(),
                inputs,
                outputs,
            },
        );
    }
    Ok(out)
}

fn collect_action_inputs_transitive(
    session: &CommandSession<'_>,
    kind: &ActionKind,
    stack: &CallStack,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<ArtifactId>,
) -> Result<()> {
    let mut queue = Vec::new();
    collect_kind_inputs(kind, resolve_tset, &mut queue);
    let mut visited = BTreeSet::new();
    let mut analysis_cache: BTreeMap<ConfiguredLabel, Arc<Value>> = BTreeMap::new();
    while let Some(id) = queue.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        out.push(id.clone());
        let Some((owner, action_idx)) = artifact_action_node(&id) else {
            continue;
        };
        let value = match analysis_cache.get(&owner) {
            Some(cached) => Arc::clone(cached),
            None => {
                let rec = session.demand_target_analysis_iterative(&owner, stack)?;
                let Some(val) = rec.value else {
                    continue;
                };
                analysis_cache.insert(owner, Arc::clone(&val));
                val
            }
        };
        let Value::TargetAnalysis(analysis) = value.as_ref() else {
            continue;
        };
        let Ok(pos) = analysis
            .actions
            .binary_search_by_key(&action_idx, |item| item.idx)
        else {
            continue;
        };
        collect_with_inputs_artifacts(&analysis.actions[pos].kind, resolve_tset, &mut queue);
    }
    Ok(())
}

fn direct_declared_deps(
    session: &CommandSession<'_>,
    decl: &TargetDecl,
) -> BTreeSet<CanonicalLabel> {
    let mut deps = BTreeSet::new();
    for raw in decl.attrs.values() {
        collect_label_strings(session, &decl.label, raw, &mut deps);
    }
    if let Some(compat) = &decl.target_compatible_with {
        collect_label_strings(session, &decl.label, compat, &mut deps);
    }
    if let Some(exec_compat) = &decl.exec_compatible_with {
        collect_label_strings(session, &decl.label, exec_compat, &mut deps);
    }
    deps
}

fn collect_label_strings(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: &RawAttrValue,
    out: &mut BTreeSet<CanonicalLabel>,
) {
    match raw {
        RawAttrValue::Str(text) => record_if_label(session, owner, text, out),
        RawAttrValue::List(items) | RawAttrValue::Concat(items) => {
            for item in items {
                collect_label_strings(session, owner, item, out);
            }
        }
        RawAttrValue::Dict(entries) => {
            for (key, val) in entries {
                record_if_label(session, owner, key, out);
                collect_label_strings(session, owner, val, out);
            }
        }
        RawAttrValue::Select(SelectExpr { branches }) => {
            for (cond, val) in branches {
                if cond != DEFAULT_SELECT_KEY {
                    record_if_label(session, owner, cond, out);
                }
                collect_label_strings(session, owner, val, out);
            }
        }
        _ => {}
    }
}

fn record_if_label(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    text: &str,
    out: &mut BTreeSet<CanonicalLabel>,
) {
    for (inner, _) in scan_embedded_locations(text) {
        if let Ok(resolved) = session.resolve_dep_label(owner, inner) {
            out.insert(resolved.target);
        }
    }
    if is_label_like(text)
        && let Ok(resolved) = session.resolve_dep_label(owner, text)
    {
        out.insert(resolved.target);
    }
}
