use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::mem;
use std::slice;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::config::select::DEFAULT_SELECT_KEY;
use crate::engine::CommandSession;
use crate::engine::action_dag::artifact_action_node;
use crate::engine::action_dag::collect_kind_inputs;
use crate::engine::analysis::WELD_VIRTUAL_REPO;
use crate::engine::exec_action::collect_with_inputs_artifacts;
use crate::engine::scheduler::CallStack;
use crate::exec::builtin_ops::glob_matches;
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
use crate::model::label::scan_embedded_locations;

type ActionKey = (ConfiguredLabel, u32);

/// Result of evaluating a `weld aquery` expression (either action nodes or artifact path sets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AqueryResult {
    Actions(Vec<AqueryAction>),
    Paths(Vec<String>),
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

#[derive(Debug, Clone)]
enum QueryExpr {
    Pattern(String),
    Set(Vec<String>),
    Deps(Box<QueryExpr>, Option<usize>),
    Rdeps(Box<QueryExpr>, Box<QueryExpr>, Option<usize>),
    Kind(String, Box<QueryExpr>),
    Inputs(Box<QueryExpr>),
    Outputs(Box<QueryExpr>),
    Union(Box<QueryExpr>, Box<QueryExpr>),
    Diff(Box<QueryExpr>, Box<QueryExpr>),
    Intersect(Box<QueryExpr>, Box<QueryExpr>),
}

enum AqueryValue {
    Actions(BTreeSet<ActionKey>),
    Paths(BTreeSet<String>),
}

struct Parser<'a> {
    tokens: &'a [String],
    pos: usize,
    mode: &'a str,
}

impl Parser<'_> {
    fn parse_expr(&mut self) -> Result<QueryExpr> {
        let mut left = self.parse_intersect()?;
        while let Some(op) = self.peek().map(String::as_str) {
            match op {
                "+" => {
                    self.pos += 1;
                    let right = self.parse_intersect()?;
                    left = QueryExpr::Union(Box::new(left), Box::new(right));
                }
                "-" => {
                    self.pos += 1;
                    let right = self.parse_intersect()?;
                    left = QueryExpr::Diff(Box::new(left), Box::new(right));
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_intersect(&mut self) -> Result<QueryExpr> {
        let mut left = self.parse_primary()?;
        while self.peek().map(String::as_str) == Some("^") {
            self.pos += 1;
            let right = self.parse_primary()?;
            left = QueryExpr::Intersect(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_primary(&mut self) -> Result<QueryExpr> {
        let token = self
            .next()
            .ok_or_else(|| anyhow!("unexpected end of query expression"))?
            .to_string();
        if token == "(" {
            let inner = self.parse_expr()?;
            self.expect(")")?;
            return Ok(inner);
        }
        if self.peek().map(String::as_str) != Some("(") {
            return Ok(QueryExpr::Pattern(token));
        }
        self.expect("(")?;
        match token.as_str() {
            "set" => {
                let mut items = Vec::new();
                while let Some(tok) = self.peek().map(String::as_str) {
                    if tok == ")" {
                        break;
                    }
                    if tok == "," {
                        self.pos += 1;
                        continue;
                    }
                    items.push(
                        self.next()
                            .ok_or_else(|| anyhow!("unterminated set(...)"))?
                            .to_string(),
                    );
                }
                self.expect(")")?;
                Ok(QueryExpr::Set(items))
            }
            "deps" => {
                let inner = self.parse_expr()?;
                let depth = self.parse_optional_depth()?;
                self.expect(")")?;
                Ok(QueryExpr::Deps(Box::new(inner), depth))
            }
            "rdeps" => {
                let universe = self.parse_expr()?;
                self.expect(",")?;
                let target = self.parse_expr()?;
                let depth = self.parse_optional_depth()?;
                self.expect(")")?;
                Ok(QueryExpr::Rdeps(
                    Box::new(universe),
                    Box::new(target),
                    depth,
                ))
            }
            "kind" => {
                let pattern = self
                    .next()
                    .ok_or_else(|| anyhow!("kind() expects pattern argument"))?
                    .to_string();
                self.expect(",")?;
                let inner = self.parse_expr()?;
                self.expect(")")?;
                Ok(QueryExpr::Kind(pattern, Box::new(inner)))
            }
            "inputs" if self.mode == "aquery" => {
                let inner = self.parse_expr()?;
                self.expect(")")?;
                Ok(QueryExpr::Inputs(Box::new(inner)))
            }
            "outputs" if self.mode == "aquery" => {
                let inner = self.parse_expr()?;
                self.expect(")")?;
                Ok(QueryExpr::Outputs(Box::new(inner)))
            }
            other @ ("inputs" | "outputs") => {
                bail!("'{other}()' is only supported in aquery, not {}", self.mode)
            }
            other => bail!("unknown {} function '{other}'", self.mode),
        }
    }

    fn parse_optional_depth(&mut self) -> Result<Option<usize>> {
        if self.peek().map(String::as_str) != Some(",") {
            return Ok(None);
        }
        self.pos += 1;
        let raw = self
            .next()
            .ok_or_else(|| anyhow!("expected numeric depth after ','"))?;
        let depth = raw
            .parse::<usize>()
            .map_err(|_| anyhow!("invalid depth '{raw}': expected non-negative integer"))?;
        Ok(Some(depth))
    }

    fn peek(&self) -> Option<&String> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&String> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &str) -> Result<()> {
        match self.next() {
            Some(actual) if actual == expected => Ok(()),
            Some(actual) => bail!("expected '{expected}', got '{actual}' in query"),
            None => bail!("expected '{expected}', reached end of query"),
        }
    }
}

fn parse_query(expr_str: &str, mode: &str) -> Result<QueryExpr> {
    let tokens = tokenize(expr_str)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        mode,
    };
    let expr = parser.parse_expr()?;
    if parser.pos != parser.tokens.len() {
        bail!(
            "unexpected trailing token '{}' in query",
            parser.tokens[parser.pos]
        );
    }
    Ok(expr)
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
            collect_uquery_deps(session, &roots, *max_depth, current_repo, stack)
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe =
                eval_uquery_expr(session, universe_expr, current_repo, current_pkg, stack)?;
            let targets = eval_uquery_expr(session, target_expr, current_repo, current_pkg, stack)?;
            collect_uquery_rdeps(
                session,
                &universe,
                &targets,
                *max_depth,
                current_repo,
                stack,
            )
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
            collect_cquery_deps(session, &roots, *max_depth, stack)
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe =
                eval_cquery_expr(session, universe_expr, current_repo, current_pkg, stack)?;
            let targets = eval_cquery_expr(session, target_expr, current_repo, current_pkg, stack)?;
            collect_cquery_rdeps(session, &universe, &targets, *max_depth, stack)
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
            Ok(AqueryValue::Actions(collect_action_deps(
                session, &roots, *max_depth, stack, index,
            )?))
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
            Ok(AqueryValue::Actions(collect_action_rdeps(
                session, &universe, &targets, *max_depth, stack, index,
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

fn expand_compatible_targets(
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

fn collect_cquery_deps(
    session: &CommandSession<'_>,
    roots: &BTreeSet<ConfiguredLabel>,
    max_depth: Option<usize>,
    stack: &CallStack,
) -> Result<BTreeSet<ConfiguredLabel>> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for root in roots {
        if visited.insert(root.clone()) {
            queue.push_back((root.clone(), 0usize));
        }
    }
    while let Some((configured, depth)) = queue.pop_front() {
        if max_depth.is_some_and(|limit| depth >= limit) {
            continue;
        }
        for dep in direct_configured_deps(session, &configured, stack)? {
            if visited.insert(dep.clone()) {
                queue.push_back((dep, depth + 1));
            }
        }
    }
    Ok(visited)
}

fn collect_cquery_rdeps(
    session: &CommandSession<'_>,
    universe: &BTreeSet<ConfiguredLabel>,
    targets: &BTreeSet<ConfiguredLabel>,
    max_depth: Option<usize>,
    stack: &CallStack,
) -> Result<BTreeSet<ConfiguredLabel>> {
    let search_space = collect_cquery_deps(session, universe, None, stack)?;
    let mut reverse: BTreeMap<ConfiguredLabel, Vec<ConfiguredLabel>> = BTreeMap::new();
    for configured in &search_space {
        for dep in direct_configured_deps(session, configured, stack)? {
            reverse.entry(dep).or_default().push(configured.clone());
        }
    }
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

fn direct_configured_deps(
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

fn collect_target_actions(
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

fn collect_action_deps(
    session: &CommandSession<'_>,
    roots: &BTreeSet<ActionKey>,
    max_depth: Option<usize>,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<BTreeSet<ActionKey>> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for root in roots {
        if visited.insert(root.clone()) {
            queue.push_back((root.clone(), 0usize));
        }
    }
    while let Some((key, depth)) = queue.pop_front() {
        if max_depth.is_some_and(|limit| depth >= limit) {
            continue;
        }
        for dep in direct_action_deps(session, &key, stack, index)? {
            if visited.insert(dep.clone()) {
                queue.push_back((dep, depth + 1));
            }
        }
    }
    Ok(visited)
}

fn collect_action_rdeps(
    session: &CommandSession<'_>,
    universe: &BTreeSet<ActionKey>,
    targets: &BTreeSet<ActionKey>,
    max_depth: Option<usize>,
    stack: &CallStack,
    index: &mut BTreeMap<ActionKey, AqueryAction>,
) -> Result<BTreeSet<ActionKey>> {
    let search_space = collect_action_deps(session, universe, None, stack, index)?;
    let mut reverse: BTreeMap<ActionKey, Vec<ActionKey>> = BTreeMap::new();
    for key in &search_space {
        for dep in direct_action_deps(session, key, stack, index)? {
            reverse.entry(dep).or_default().push(key.clone());
        }
    }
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
    while let Some(id) = queue.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        out.push(id.clone());
        let Some((owner, action_idx)) = artifact_action_node(&id) else {
            continue;
        };
        let (analysis, _) = session.demand_target_analysis(&owner, stack)?;
        let Ok(pos) = analysis
            .actions
            .binary_search_by_key(&action_idx, |item| item.idx)
        else {
            continue;
        };
        let mut nested = Vec::new();
        if collect_with_inputs_artifacts(&analysis.actions[pos].kind, resolve_tset, &mut nested) {
            queue.extend(nested);
        }
    }
    Ok(())
}

fn direct_action_deps(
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
    for id in raw_inputs {
        if let Some(dep_key) = artifact_action_node(&id) {
            index_target_actions(session, &dep_key.0, stack, index)?;
            if index.contains_key(&dep_key) {
                deps.insert(dep_key);
            }
        }
    }
    Ok(deps)
}

fn collect_uquery_deps(
    session: &CommandSession<'_>,
    roots: &BTreeSet<String>,
    max_depth: Option<usize>,
    current_repo: &RepoId,
    stack: &CallStack,
) -> Result<BTreeSet<String>> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for root in roots {
        if visited.insert(root.clone()) {
            queue.push_back((root.clone(), 0usize));
        }
    }
    while let Some((raw, depth)) = queue.pop_front() {
        if max_depth.is_some_and(|limit| depth >= limit) {
            continue;
        }
        let label = CanonicalLabel::parse(&raw, current_repo, "")?;
        if label.repo.as_str() == WELD_VIRTUAL_REPO {
            continue;
        }
        let (decl, _) = session.demand_target_decl(&label, stack)?;
        for dep in direct_declared_deps(session, &decl) {
            if visited.insert(dep.clone()) {
                queue.push_back((dep, depth + 1));
            }
        }
    }
    Ok(visited)
}

fn collect_uquery_rdeps(
    session: &CommandSession<'_>,
    universe: &BTreeSet<String>,
    targets: &BTreeSet<String>,
    max_depth: Option<usize>,
    current_repo: &RepoId,
    stack: &CallStack,
) -> Result<BTreeSet<String>> {
    let search_space = collect_uquery_deps(session, universe, None, current_repo, stack)?;
    let mut reverse: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for raw in &search_space {
        let label = CanonicalLabel::parse(raw, current_repo, "")?;
        if label.repo.as_str() == WELD_VIRTUAL_REPO {
            continue;
        }
        let (decl, _) = session.demand_target_decl(&label, stack)?;
        for dep in direct_declared_deps(session, &decl) {
            reverse.entry(dep).or_default().push(raw.clone());
        }
    }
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

fn direct_declared_deps(session: &CommandSession<'_>, decl: &TargetDecl) -> BTreeSet<String> {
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
    out: &mut BTreeSet<String>,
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
    out: &mut BTreeSet<String>,
) {
    let embedded = scan_embedded_locations(text);
    for (inner, _) in &embedded {
        if let Ok(resolved) = session.resolve_dep_label(owner, inner) {
            out.insert(resolved.target.canonical());
        }
    }
    if (text.starts_with(':') || text.starts_with("//") || text.starts_with('@'))
        && let Ok(resolved) = session.resolve_dep_label(owner, text)
    {
        out.insert(resolved.target.canonical());
    }
}

fn tokenize(input: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let chars: Vec<char> = input.chars().collect();
    for idx in 0..chars.len() {
        let ch = chars[idx];
        if let Some(active) = quote {
            if ch == active {
                quote = None;
                tokens.push(mem::take(&mut current));
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            if !current.is_empty() {
                tokens.push(mem::take(&mut current));
            }
            quote = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(mem::take(&mut current));
            }
            continue;
        }
        if matches!(ch, '(' | ')' | ',') {
            if !current.is_empty() {
                tokens.push(mem::take(&mut current));
            }
            tokens.push(ch.to_string());
            continue;
        }
        if matches!(ch, '+' | '-' | '^') {
            let prev_delim = current.is_empty() && (idx == 0 || is_operator_delim(chars[idx - 1]));
            let next_delim = idx + 1 == chars.len() || is_operator_delim(chars[idx + 1]);
            if prev_delim && next_delim {
                tokens.push(ch.to_string());
                continue;
            }
        }
        current.push(ch);
    }
    if quote.is_some() {
        bail!("unterminated quote in query expression");
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

fn is_operator_delim(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '(' | ')' | ',')
}
