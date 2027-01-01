mod graph;
mod parser;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::mem;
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

#[derive(Clone, Copy)]
enum SetOp {
    Union,
    Diff,
    Intersect,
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
    let result = eval_target_expr(
        session,
        &expr,
        stack,
        &|items| {
            Ok(session
                .expand_patterns(items, current_repo, current_pkg, stack)?
                .into_iter()
                .map(|(label, _)| label)
                .collect())
        },
        &|label| direct_uquery_deps(session, label, stack),
        |label| label,
    )?;
    Ok(result.into_iter().map(|label| label.canonical()).collect())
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
    let result = eval_target_expr(
        session,
        &expr,
        stack,
        &|items| expand_compatible_targets(session, items, current_repo, current_pkg, stack),
        &|configured| direct_configured_deps(session, configured, stack),
        |configured| &configured.target,
    )?;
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
                .filter_map(|key| index.remove(&key))
                .collect(),
        )),
        AqueryValue::Paths(paths) => Ok(AqueryResult::Paths(paths.into_iter().collect())),
    }
}

fn eval_target_expr<N: Ord + Clone>(
    session: &CommandSession<'_>,
    expr: &QueryExpr,
    stack: &CallStack,
    expand: &impl Fn(&[String]) -> Result<BTreeSet<N>>,
    direct_deps: &impl Fn(&N) -> Result<BTreeSet<N>>,
    label_of: fn(&N) -> &CanonicalLabel,
) -> Result<BTreeSet<N>> {
    match expr {
        QueryExpr::Pattern(pattern) => expand(slice::from_ref(pattern)),
        QueryExpr::Set(items) => expand(items),
        QueryExpr::Deps(inner, max_depth) => {
            let roots = eval_target_expr(session, inner, stack, expand, direct_deps, label_of)?;
            bfs_deps(&roots, *max_depth, direct_deps)
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe =
                eval_target_expr(session, universe_expr, stack, expand, direct_deps, label_of)?;
            let targets =
                eval_target_expr(session, target_expr, stack, expand, direct_deps, label_of)?;
            bfs_rdeps(&universe, &targets, *max_depth, direct_deps)
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates =
                eval_target_expr(session, inner, stack, expand, direct_deps, label_of)?;
            let mut matched = BTreeSet::new();
            for item in candidates {
                let label = label_of(&item);
                if label.repo.as_str() == WELD_VIRTUAL_REPO {
                    continue;
                }
                let (decl, _) = session.demand_target_decl(label, stack)?;
                if matches_kind(pattern, &decl.rule.name) {
                    matched.insert(item);
                }
            }
            Ok(matched)
        }
        QueryExpr::Union(left, right) => eval_target_set_op(
            SetOp::Union,
            session,
            left,
            right,
            stack,
            expand,
            direct_deps,
            label_of,
        ),
        QueryExpr::Diff(left, right) => eval_target_set_op(
            SetOp::Diff,
            session,
            left,
            right,
            stack,
            expand,
            direct_deps,
            label_of,
        ),
        QueryExpr::Intersect(left, right) => eval_target_set_op(
            SetOp::Intersect,
            session,
            left,
            right,
            stack,
            expand,
            direct_deps,
            label_of,
        ),
        QueryExpr::Inputs(_) | QueryExpr::Outputs(_) => bail!("inputs/outputs require aquery"),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_target_set_op<N: Ord + Clone>(
    op: SetOp,
    session: &CommandSession<'_>,
    left: &QueryExpr,
    right: &QueryExpr,
    stack: &CallStack,
    expand: &impl Fn(&[String]) -> Result<BTreeSet<N>>,
    direct_deps: &impl Fn(&N) -> Result<BTreeSet<N>>,
    label_of: fn(&N) -> &CanonicalLabel,
) -> Result<BTreeSet<N>> {
    let a = eval_target_expr(session, left, stack, expand, direct_deps, label_of)?;
    let b = eval_target_expr(session, right, stack, expand, direct_deps, label_of)?;
    Ok(apply_set_op(op, a, b))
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
                    index
                        .get(key)
                        .is_some_and(|action| matches_kind(pattern, &action.category))
                })
                .collect();
            Ok(AqueryValue::Actions(matched))
        }
        QueryExpr::Inputs(inner) => eval_aquery_paths(
            session,
            inner,
            current_repo,
            current_pkg,
            stack,
            index,
            true,
        ),
        QueryExpr::Outputs(inner) => eval_aquery_paths(
            session,
            inner,
            current_repo,
            current_pkg,
            stack,
            index,
            false,
        ),
        QueryExpr::Union(left, right) => combine_aquery_exprs(
            SetOp::Union,
            session,
            left,
            right,
            current_repo,
            current_pkg,
            stack,
            index,
        ),
        QueryExpr::Diff(left, right) => combine_aquery_exprs(
            SetOp::Diff,
            session,
            left,
            right,
            current_repo,
            current_pkg,
            stack,
            index,
        ),
        QueryExpr::Intersect(left, right) => combine_aquery_exprs(
            SetOp::Intersect,
            session,
            left,
            right,
            current_repo,
            current_pkg,
            stack,
            index,
        ),
    }
}

fn eval_aquery_paths(
    session: &CommandSession<'_>,
    inner: &QueryExpr,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
    inputs: bool,
) -> Result<AqueryValue> {
    let actions = expect_actions(
        eval_aquery_expr(session, inner, current_repo, current_pkg, stack, index)?,
        if inputs { "inputs" } else { "outputs" },
    )?;
    let mut paths = BTreeSet::new();
    for key in actions {
        if let Some(action) = index.get(&key) {
            let items = if inputs {
                &action.inputs
            } else {
                &action.outputs
            };
            paths.extend(items.iter().cloned());
        }
    }
    Ok(AqueryValue::Paths(paths))
}

#[allow(clippy::too_many_arguments)]
fn combine_aquery_exprs(
    op: SetOp,
    session: &CommandSession<'_>,
    left: &QueryExpr,
    right: &QueryExpr,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<AqueryValue> {
    let lhs = eval_aquery_expr(session, left, current_repo, current_pkg, stack, index)?;
    let rhs = eval_aquery_expr(session, right, current_repo, current_pkg, stack, index)?;
    match (lhs, rhs) {
        (AqueryValue::Actions(a), AqueryValue::Actions(b)) => {
            Ok(AqueryValue::Actions(apply_set_op(op, a, b)))
        }
        (AqueryValue::Paths(a), AqueryValue::Paths(b)) => {
            Ok(AqueryValue::Paths(apply_set_op(op, a, b)))
        }
        _ => {
            let verb = match op {
                SetOp::Union => "union",
                SetOp::Diff => "subtract",
                SetOp::Intersect => "intersect",
            };
            bail!("cannot {verb} action set with path set in aquery")
        }
    }
}

fn apply_set_op<T: Ord>(op: SetOp, mut a: BTreeSet<T>, mut b: BTreeSet<T>) -> BTreeSet<T> {
    match op {
        SetOp::Union => {
            if a.len() < b.len() {
                mem::swap(&mut a, &mut b);
            }
            a.extend(b);
            a
        }
        SetOp::Diff => {
            a.retain(|item| !b.contains(item));
            a
        }
        SetOp::Intersect => {
            if a.len() > b.len() {
                mem::swap(&mut a, &mut b);
            }
            a.retain(|item| b.contains(item));
            a
        }
    }
}

fn matches_kind(pattern: &str, value: &str) -> bool {
    value.contains(pattern) || glob_matches(pattern, value)
}

fn expect_actions(value: AqueryValue, func: &str) -> Result<BTreeSet<ActionKey>> {
    match value {
        AqueryValue::Actions(actions) => Ok(actions),
        AqueryValue::Paths(_) => bail!("'{func}()' expects an action set, got artifact paths"),
    }
}
