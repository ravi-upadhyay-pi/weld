mod graph;
mod parser;

use std::collections::BTreeSet;
use std::mem;
use std::slice;

use anyhow::Result;
use anyhow::bail;

use crate::config::WELD_VIRTUAL_REPO;
use crate::engine::CommandSession;
use crate::engine::query::graph::ActionGraphIndex;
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

#[derive(Clone, Copy)]
enum SetOp {
    Union,
    Diff,
    Intersect,
}

#[derive(Clone, Copy)]
enum PathKind {
    Inputs,
    Outputs,
}

impl PathKind {
    fn label(self) -> &'static str {
        match self {
            Self::Inputs => "inputs",
            Self::Outputs => "outputs",
        }
    }

    fn items(self, action: &AqueryAction) -> &[String] {
        match self {
            Self::Inputs => &action.inputs,
            Self::Outputs => &action.outputs,
        }
    }
}

struct TargetEvalCtx<'a, 'rt, N, E, D> {
    session: &'a CommandSession<'rt>,
    stack: &'a CallStack,
    expand: E,
    direct_deps: D,
    label_of: fn(&N) -> &CanonicalLabel,
}

struct AqueryEvalCtx<'a, 'rt> {
    session: &'a CommandSession<'rt>,
    current_repo: &'a RepoId,
    current_pkg: &'a str,
    stack: &'a CallStack,
    index: ActionGraphIndex,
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
    let ctx = TargetEvalCtx {
        session,
        stack,
        expand: |items: &[String]| {
            Ok(session
                .expand_patterns(items, current_repo, current_pkg, stack)?
                .into_iter()
                .map(|(label, _)| label)
                .collect())
        },
        direct_deps: |label: &CanonicalLabel| direct_uquery_deps(session, label, stack),
        label_of: |label| label,
    };
    let result = eval_target_expr(&ctx, &expr)?;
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
    let ctx = TargetEvalCtx {
        session,
        stack,
        expand: |items: &[String]| {
            expand_compatible_targets(session, items, current_repo, current_pkg, stack)
        },
        direct_deps: |configured: &ConfiguredLabel| {
            direct_configured_deps(session, configured, stack)
        },
        label_of: |configured: &ConfiguredLabel| &configured.target,
    };
    let mut labels: Vec<CanonicalLabel> = eval_target_expr(&ctx, &expr)?
        .into_iter()
        .map(|configured| configured.target)
        .collect();
    labels.sort_unstable();
    labels.dedup();
    Ok(labels.into_iter().map(|label| label.canonical()).collect())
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
    let mut ctx = AqueryEvalCtx {
        session,
        current_repo,
        current_pkg,
        stack,
        index: ActionGraphIndex::default(),
    };
    match eval_aquery_expr(&mut ctx, &expr)? {
        AqueryValue::Actions(keys) => Ok(AqueryResult::Actions(
            keys.into_iter()
                .filter_map(|key| ctx.index.actions.remove(&key))
                .collect(),
        )),
        AqueryValue::Paths(paths) => Ok(AqueryResult::Paths(paths.into_iter().collect())),
    }
}

fn eval_target_expr<N, E, D>(
    ctx: &TargetEvalCtx<'_, '_, N, E, D>,
    expr: &QueryExpr,
) -> Result<BTreeSet<N>>
where
    N: Ord + Clone,
    E: Fn(&[String]) -> Result<BTreeSet<N>>,
    D: Fn(&N) -> Result<BTreeSet<N>>,
{
    match expr {
        QueryExpr::Pattern(pattern) => (ctx.expand)(slice::from_ref(pattern)),
        QueryExpr::Set(items) => (ctx.expand)(items),
        QueryExpr::Deps(inner, max_depth) => {
            let roots = eval_target_expr(ctx, inner)?;
            bfs_deps(&roots, *max_depth, &ctx.direct_deps)
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe = eval_target_expr(ctx, universe_expr)?;
            let targets = eval_target_expr(ctx, target_expr)?;
            bfs_rdeps(&universe, &targets, *max_depth, &ctx.direct_deps)
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates = eval_target_expr(ctx, inner)?;
            let mut matched = BTreeSet::new();
            for item in candidates {
                let label = (ctx.label_of)(&item);
                if label.repo.as_str() == WELD_VIRTUAL_REPO {
                    continue;
                }
                let (decl, _) = ctx.session.demand_target_decl(label, ctx.stack)?;
                if matches_kind(pattern, &decl.rule.name) {
                    matched.insert(item);
                }
            }
            Ok(matched)
        }
        QueryExpr::Union(left, right)
        | QueryExpr::Diff(left, right)
        | QueryExpr::Intersect(left, right) => {
            let op = set_op_of(expr);
            let lhs = eval_target_expr(ctx, left)?;
            let rhs = eval_target_expr(ctx, right)?;
            Ok(apply_set_op(op, lhs, rhs))
        }
        QueryExpr::Inputs(_) | QueryExpr::Outputs(_) => bail!("inputs/outputs require aquery"),
    }
}

fn eval_aquery_expr(ctx: &mut AqueryEvalCtx<'_, '_>, expr: &QueryExpr) -> Result<AqueryValue> {
    match expr {
        QueryExpr::Pattern(_) | QueryExpr::Set(_) => {
            let patterns = match expr {
                QueryExpr::Pattern(pattern) => slice::from_ref(pattern),
                QueryExpr::Set(items) => items.as_slice(),
                _ => unreachable!(),
            };
            let targets = expand_compatible_targets(
                ctx.session,
                patterns,
                ctx.current_repo,
                ctx.current_pkg,
                ctx.stack,
            )?;
            Ok(AqueryValue::Actions(collect_target_actions(
                ctx.session,
                &targets,
                ctx.stack,
                &mut ctx.index,
            )?))
        }
        QueryExpr::Deps(inner, max_depth) => {
            let roots = expect_actions(eval_aquery_expr(ctx, inner)?, "deps")?;
            Ok(AqueryValue::Actions(bfs_deps(&roots, *max_depth, |key| {
                direct_action_deps(ctx.session, key, ctx.stack, &mut ctx.index)
            })?))
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe = expect_actions(eval_aquery_expr(ctx, universe_expr)?, "rdeps")?;
            let targets = expect_actions(eval_aquery_expr(ctx, target_expr)?, "rdeps")?;
            Ok(AqueryValue::Actions(bfs_rdeps(
                &universe,
                &targets,
                *max_depth,
                |key| direct_action_deps(ctx.session, key, ctx.stack, &mut ctx.index),
            )?))
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates = expect_actions(eval_aquery_expr(ctx, inner)?, "kind")?;
            let matched = candidates
                .into_iter()
                .filter(|key| {
                    ctx.index
                        .actions
                        .get(key)
                        .is_some_and(|action| matches_kind(pattern, &action.category))
                })
                .collect();
            Ok(AqueryValue::Actions(matched))
        }
        QueryExpr::Inputs(inner) | QueryExpr::Outputs(inner) => {
            let path_kind = if matches!(expr, QueryExpr::Inputs(_)) {
                PathKind::Inputs
            } else {
                PathKind::Outputs
            };
            eval_aquery_paths(ctx, inner, path_kind)
        }
        QueryExpr::Union(left, right)
        | QueryExpr::Diff(left, right)
        | QueryExpr::Intersect(left, right) => {
            combine_aquery_exprs(ctx, set_op_of(expr), left, right)
        }
    }
}

fn eval_aquery_paths(
    ctx: &mut AqueryEvalCtx<'_, '_>,
    inner: &QueryExpr,
    path_kind: PathKind,
) -> Result<AqueryValue> {
    let actions = expect_actions(eval_aquery_expr(ctx, inner)?, path_kind.label())?;
    let mut paths = BTreeSet::new();
    for key in actions {
        let Some(action) = ctx.index.actions.get(&key) else {
            continue;
        };
        paths.extend(path_kind.items(action).iter().cloned());
    }
    Ok(AqueryValue::Paths(paths))
}

fn combine_aquery_exprs(
    ctx: &mut AqueryEvalCtx<'_, '_>,
    op: SetOp,
    left: &QueryExpr,
    right: &QueryExpr,
) -> Result<AqueryValue> {
    let lhs = eval_aquery_expr(ctx, left)?;
    let rhs = eval_aquery_expr(ctx, right)?;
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

fn set_op_of(expr: &QueryExpr) -> SetOp {
    match expr {
        QueryExpr::Union(_, _) => SetOp::Union,
        QueryExpr::Diff(_, _) => SetOp::Diff,
        QueryExpr::Intersect(_, _) => SetOp::Intersect,
        _ => unreachable!("expected set operation expression"),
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
    value.contains(pattern) || wildcard_matches(pattern, value)
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let val: Vec<char> = value.chars().collect();
    let (mut p_idx, mut v_idx) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while v_idx < val.len() {
        if p_idx < pat.len() && (pat[p_idx] == '?' || pat[p_idx] == val[v_idx]) {
            p_idx += 1;
            v_idx += 1;
        } else if p_idx < pat.len() && pat[p_idx] == '*' {
            star_idx = Some(p_idx);
            match_idx = v_idx;
            p_idx += 1;
        } else if let Some(star) = star_idx {
            p_idx = star + 1;
            match_idx += 1;
            v_idx = match_idx;
        } else {
            return false;
        }
    }
    while p_idx < pat.len() && pat[p_idx] == '*' {
        p_idx += 1;
    }
    p_idx == pat.len()
}

fn expect_actions(value: AqueryValue, func: &str) -> Result<BTreeSet<ActionKey>> {
    match value {
        AqueryValue::Actions(actions) => Ok(actions),
        AqueryValue::Paths(_) => bail!("'{func}()' expects an action set, got artifact paths"),
    }
}
