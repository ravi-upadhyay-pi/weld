mod graph;
mod parser;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::slice;

use anyhow::Result;
use anyhow::bail;

use crate::engine::CommandSession;
use crate::engine::analysis::WELD_VIRTUAL_REPO;
use crate::engine::query::graph::ActionKey;
use crate::engine::query::graph::bfs_deps;
use crate::engine::query::graph::bfs_rdeps;
use crate::engine::query::graph::collect_target_actions;
use crate::engine::query::graph::direct_action_deps;
use crate::engine::query::graph::direct_configured_deps;
use crate::engine::query::graph::direct_uquery_deps;
use crate::engine::query::graph::expand_compatible_targets;
use crate::engine::query::parser::QueryExpr;
use crate::engine::query::parser::parse_query;
use crate::engine::scheduler::CallStack;
use crate::fs_util::glob_matches;
use crate::model::AqueryAction;
use crate::model::CanonicalLabel;
use crate::model::ConfiguredLabel;
use crate::model::RepoId;

/// Result of evaluating a `weld aquery` expression (either action nodes or artifact path sets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AqueryResult {
    Actions(Vec<AqueryAction>),
    Paths(Vec<String>),
}

enum AqueryValue {
    Actions(BTreeSet<ActionKey>),
    Paths(BTreeSet<String>),
}

/// Evaluates a `weld uquery` expression over declared targets (including all `select()` branches).
pub fn eval_uquery(
    session: &CommandSession<'_>,
    expr_str: &str,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<Vec<String>> {
    let expr = parse_query(expr_str, "uquery")?;
    let result = eval_uquery_expr(session, &expr, current_repo, current_pkg, stack)?;
    Ok(result.into_iter().collect())
}

/// Evaluates a `weld cquery` expression over configured targets (respects `select()`, skips incompatible).
pub fn eval_cquery(
    session: &CommandSession<'_>,
    expr_str: &str,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<Vec<String>> {
    let expr = parse_query(expr_str, "cquery")?;
    let result = eval_cquery_expr(session, &expr, current_repo, current_pkg, stack)?;
    Ok(result
        .into_iter()
        .map(|configured| configured.target.canonical())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

/// Evaluates a `weld aquery` expression over declared actions of configured targets.
pub fn eval_aquery(
    session: &CommandSession<'_>,
    expr_str: &str,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<AqueryResult> {
    let expr = parse_query(expr_str, "aquery")?;
    let mut index = BTreeMap::new();
    match eval_aquery_expr(session, &expr, current_repo, current_pkg, stack, &mut index)? {
        AqueryValue::Actions(keys) => Ok(AqueryResult::Actions(
            keys.into_iter()
                .filter_map(|key| index.get(&key).cloned())
                .collect(),
        )),
        AqueryValue::Paths(paths) => Ok(AqueryResult::Paths(paths.into_iter().collect())),
    }
}

fn eval_uquery_expr(
    session: &CommandSession<'_>,
    expr: &QueryExpr,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<BTreeSet<String>> {
    match expr {
        QueryExpr::Pattern(pattern) => {
            let expanded = session.expand_patterns(
                slice::from_ref(pattern),
                current_repo,
                current_pkg,
                stack,
            )?;
            Ok(expanded
                .into_iter()
                .map(|(label, _)| label.canonical())
                .collect())
        }
        QueryExpr::Set(items) => {
            let expanded = session.expand_patterns(items, current_repo, current_pkg, stack)?;
            Ok(expanded
                .into_iter()
                .map(|(label, _)| label.canonical())
                .collect())
        }
        QueryExpr::Deps(inner, max_depth) => {
            let roots = eval_uquery_expr(session, inner, current_repo, current_pkg, stack)?;
            bfs_deps(&roots, *max_depth, |raw| {
                direct_uquery_deps(session, raw, current_repo, stack)
            })
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe =
                eval_uquery_expr(session, universe_expr, current_repo, current_pkg, stack)?;
            let targets = eval_uquery_expr(session, target_expr, current_repo, current_pkg, stack)?;
            bfs_rdeps(&universe, &targets, *max_depth, |raw| {
                direct_uquery_deps(session, raw, current_repo, stack)
            })
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates = eval_uquery_expr(session, inner, current_repo, current_pkg, stack)?;
            let mut matched = BTreeSet::new();
            for raw_label in candidates {
                let label = CanonicalLabel::parse(&raw_label, current_repo, "")?;
                if label.repo.as_str() == WELD_VIRTUAL_REPO {
                    continue;
                }
                let (decl, _) = session.demand_target_decl(&label, stack)?;
                if decl.rule.name.contains(pattern) || glob_matches(pattern, &decl.rule.name) {
                    matched.insert(raw_label);
                }
            }
            Ok(matched)
        }
        QueryExpr::Union(left, right) => {
            let mut a = eval_uquery_expr(session, left, current_repo, current_pkg, stack)?;
            a.extend(eval_uquery_expr(
                session,
                right,
                current_repo,
                current_pkg,
                stack,
            )?);
            Ok(a)
        }
        QueryExpr::Diff(left, right) => {
            let a = eval_uquery_expr(session, left, current_repo, current_pkg, stack)?;
            let b = eval_uquery_expr(session, right, current_repo, current_pkg, stack)?;
            Ok(a.difference(&b).cloned().collect())
        }
        QueryExpr::Intersect(left, right) => {
            let a = eval_uquery_expr(session, left, current_repo, current_pkg, stack)?;
            let b = eval_uquery_expr(session, right, current_repo, current_pkg, stack)?;
            Ok(a.intersection(&b).cloned().collect())
        }
        QueryExpr::Inputs(_) | QueryExpr::Outputs(_) => bail!("inputs/outputs require aquery"),
    }
}

fn eval_cquery_expr(
    session: &CommandSession<'_>,
    expr: &QueryExpr,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<BTreeSet<ConfiguredLabel>> {
    match expr {
        QueryExpr::Pattern(pattern) => expand_compatible_targets(
            session,
            slice::from_ref(pattern),
            current_repo,
            current_pkg,
            stack,
        ),
        QueryExpr::Set(items) => {
            expand_compatible_targets(session, items, current_repo, current_pkg, stack)
        }
        QueryExpr::Deps(inner, max_depth) => {
            let roots = eval_cquery_expr(session, inner, current_repo, current_pkg, stack)?;
            bfs_deps(&roots, *max_depth, |configured| {
                direct_configured_deps(session, configured, stack)
            })
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe =
                eval_cquery_expr(session, universe_expr, current_repo, current_pkg, stack)?;
            let targets = eval_cquery_expr(session, target_expr, current_repo, current_pkg, stack)?;
            bfs_rdeps(&universe, &targets, *max_depth, |configured| {
                direct_configured_deps(session, configured, stack)
            })
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates = eval_cquery_expr(session, inner, current_repo, current_pkg, stack)?;
            let mut matched = BTreeSet::new();
            for configured in candidates {
                if configured.target.repo.as_str() == WELD_VIRTUAL_REPO {
                    continue;
                }
                let (decl, _) = session.demand_target_decl(&configured.target, stack)?;
                if decl.rule.name.contains(pattern) || glob_matches(pattern, &decl.rule.name) {
                    matched.insert(configured);
                }
            }
            Ok(matched)
        }
        QueryExpr::Union(left, right) => {
            let mut a = eval_cquery_expr(session, left, current_repo, current_pkg, stack)?;
            a.extend(eval_cquery_expr(
                session,
                right,
                current_repo,
                current_pkg,
                stack,
            )?);
            Ok(a)
        }
        QueryExpr::Diff(left, right) => {
            let a = eval_cquery_expr(session, left, current_repo, current_pkg, stack)?;
            let b = eval_cquery_expr(session, right, current_repo, current_pkg, stack)?;
            Ok(a.difference(&b).cloned().collect())
        }
        QueryExpr::Intersect(left, right) => {
            let a = eval_cquery_expr(session, left, current_repo, current_pkg, stack)?;
            let b = eval_cquery_expr(session, right, current_repo, current_pkg, stack)?;
            Ok(a.intersection(&b).cloned().collect())
        }
        QueryExpr::Inputs(_) | QueryExpr::Outputs(_) => bail!("inputs/outputs require aquery"),
    }
}

fn eval_aquery_expr(
    session: &CommandSession<'_>,
    expr: &QueryExpr,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<AqueryValue> {
    match expr {
        QueryExpr::Pattern(pattern) => {
            let targets = expand_compatible_targets(
                session,
                slice::from_ref(pattern),
                current_repo,
                current_pkg,
                stack,
            )?;
            Ok(AqueryValue::Actions(collect_target_actions(
                session, &targets, stack, index,
            )?))
        }
        QueryExpr::Set(items) => {
            let targets =
                expand_compatible_targets(session, items, current_repo, current_pkg, stack)?;
            Ok(AqueryValue::Actions(collect_target_actions(
                session, &targets, stack, index,
            )?))
        }
        QueryExpr::Deps(inner, max_depth) => {
            let roots = expect_actions(
                eval_aquery_expr(session, inner, current_repo, current_pkg, stack, index)?,
                "deps",
            )?;
            Ok(AqueryValue::Actions(bfs_deps(&roots, *max_depth, |key| {
                direct_action_deps(session, key, stack, index)
            })?))
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe = expect_actions(
                eval_aquery_expr(
                    session,
                    universe_expr,
                    current_repo,
                    current_pkg,
                    stack,
                    index,
                )?,
                "rdeps",
            )?;
            let targets = expect_actions(
                eval_aquery_expr(
                    session,
                    target_expr,
                    current_repo,
                    current_pkg,
                    stack,
                    index,
                )?,
                "rdeps",
            )?;
            Ok(AqueryValue::Actions(bfs_rdeps(
                &universe,
                &targets,
                *max_depth,
                |key| direct_action_deps(session, key, stack, index),
            )?))
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates = expect_actions(
                eval_aquery_expr(session, inner, current_repo, current_pkg, stack, index)?,
                "kind",
            )?;
            let matched = candidates
                .into_iter()
                .filter(|key| {
                    index.get(key).is_some_and(|action| {
                        action.category.contains(pattern) || glob_matches(pattern, &action.category)
                    })
                })
                .collect();
            Ok(AqueryValue::Actions(matched))
        }
        QueryExpr::Inputs(inner) => {
            let actions = expect_actions(
                eval_aquery_expr(session, inner, current_repo, current_pkg, stack, index)?,
                "inputs",
            )?;
            let mut paths = BTreeSet::new();
            for key in actions {
                if let Some(action) = index.get(&key) {
                    paths.extend(action.inputs.iter().cloned());
                }
            }
            Ok(AqueryValue::Paths(paths))
        }
        QueryExpr::Outputs(inner) => {
            let actions = expect_actions(
                eval_aquery_expr(session, inner, current_repo, current_pkg, stack, index)?,
                "outputs",
            )?;
            let mut paths = BTreeSet::new();
            for key in actions {
                if let Some(action) = index.get(&key) {
                    paths.extend(action.outputs.iter().cloned());
                }
            }
            Ok(AqueryValue::Paths(paths))
        }
        QueryExpr::Union(left, right) => {
            let lhs = eval_aquery_expr(session, left, current_repo, current_pkg, stack, index)?;
            let rhs = eval_aquery_expr(session, right, current_repo, current_pkg, stack, index)?;
            match (lhs, rhs) {
                (AqueryValue::Actions(mut a), AqueryValue::Actions(b)) => {
                    a.extend(b);
                    Ok(AqueryValue::Actions(a))
                }
                (AqueryValue::Paths(mut a), AqueryValue::Paths(b)) => {
                    a.extend(b);
                    Ok(AqueryValue::Paths(a))
                }
                _ => bail!("cannot union action set with path set in aquery"),
            }
        }
        QueryExpr::Diff(left, right) => {
            let lhs = eval_aquery_expr(session, left, current_repo, current_pkg, stack, index)?;
            let rhs = eval_aquery_expr(session, right, current_repo, current_pkg, stack, index)?;
            match (lhs, rhs) {
                (AqueryValue::Actions(a), AqueryValue::Actions(b)) => {
                    Ok(AqueryValue::Actions(a.difference(&b).cloned().collect()))
                }
                (AqueryValue::Paths(a), AqueryValue::Paths(b)) => {
                    Ok(AqueryValue::Paths(a.difference(&b).cloned().collect()))
                }
                _ => bail!("cannot subtract action set and path set in aquery"),
            }
        }
        QueryExpr::Intersect(left, right) => {
            let lhs = eval_aquery_expr(session, left, current_repo, current_pkg, stack, index)?;
            let rhs = eval_aquery_expr(session, right, current_repo, current_pkg, stack, index)?;
            match (lhs, rhs) {
                (AqueryValue::Actions(a), AqueryValue::Actions(b)) => {
                    Ok(AqueryValue::Actions(a.intersection(&b).cloned().collect()))
                }
                (AqueryValue::Paths(a), AqueryValue::Paths(b)) => {
                    Ok(AqueryValue::Paths(a.intersection(&b).cloned().collect()))
                }
                _ => bail!("cannot intersect action set with path set in aquery"),
            }
        }
    }
}

fn expect_actions(value: AqueryValue, func: &str) -> Result<BTreeSet<ActionKey>> {
    match value {
        AqueryValue::Actions(actions) => Ok(actions),
        AqueryValue::Paths(_) => bail!("'{func}()' expects an action set, got artifact paths"),
    }
}
