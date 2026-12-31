use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::mem;
use std::slice;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::config::select::DEFAULT_SELECT_KEY;
use crate::engine::CommandSession;
use crate::engine::analysis::WELD_VIRTUAL_REPO;
use crate::engine::scheduler::CallStack;
use crate::exec::builtin_ops::glob_matches;
use crate::model::CanonicalLabel;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::SelectExpr;
use crate::model::TargetDecl;
use crate::model::label::scan_embedded_locations;

/// Evaluates a `weld uquery` expression over declared targets (including all `select()` branches).
pub fn eval_uquery(
    session: &CommandSession<'_>,
    expr_str: &str,
    current_repo: &RepoId,
    current_pkg: &str,
    stack: &CallStack,
) -> Result<Vec<String>> {
    let tokens = tokenize(expr_str)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
    };
    let expr = parser.parse_expr()?;
    if parser.pos != parser.tokens.len() {
        bail!(
            "unexpected trailing token '{}' in query",
            parser.tokens[parser.pos]
        );
    }
    let result = eval_expr(session, &expr, current_repo, current_pkg, stack)?;
    Ok(result.into_iter().collect())
}

#[derive(Debug, Clone)]
enum QueryExpr {
    Pattern(String),
    Set(Vec<String>),
    Deps(Box<QueryExpr>, Option<usize>),
    Rdeps(Box<QueryExpr>, Box<QueryExpr>, Option<usize>),
    Kind(String, Box<QueryExpr>),
    Union(Box<QueryExpr>, Box<QueryExpr>),
    Diff(Box<QueryExpr>, Box<QueryExpr>),
    Intersect(Box<QueryExpr>, Box<QueryExpr>),
}

struct Parser<'a> {
    tokens: &'a [String],
    pos: usize,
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
            other => bail!("unknown uquery function '{other}'"),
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

fn eval_expr(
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
            let roots = eval_expr(session, inner, current_repo, current_pkg, stack)?;
            collect_deps(session, &roots, *max_depth, current_repo, stack)
        }
        QueryExpr::Rdeps(universe_expr, target_expr, max_depth) => {
            let universe = eval_expr(session, universe_expr, current_repo, current_pkg, stack)?;
            let targets = eval_expr(session, target_expr, current_repo, current_pkg, stack)?;
            collect_rdeps(
                session,
                &universe,
                &targets,
                *max_depth,
                current_repo,
                stack,
            )
        }
        QueryExpr::Kind(pattern, inner) => {
            let candidates = eval_expr(session, inner, current_repo, current_pkg, stack)?;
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
            let mut a = eval_expr(session, left, current_repo, current_pkg, stack)?;
            a.extend(eval_expr(session, right, current_repo, current_pkg, stack)?);
            Ok(a)
        }
        QueryExpr::Diff(left, right) => {
            let a = eval_expr(session, left, current_repo, current_pkg, stack)?;
            let b = eval_expr(session, right, current_repo, current_pkg, stack)?;
            Ok(a.difference(&b).cloned().collect())
        }
        QueryExpr::Intersect(left, right) => {
            let a = eval_expr(session, left, current_repo, current_pkg, stack)?;
            let b = eval_expr(session, right, current_repo, current_pkg, stack)?;
            Ok(a.intersection(&b).cloned().collect())
        }
    }
}

fn collect_deps(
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

fn collect_rdeps(
    session: &CommandSession<'_>,
    universe: &BTreeSet<String>,
    targets: &BTreeSet<String>,
    max_depth: Option<usize>,
    current_repo: &RepoId,
    stack: &CallStack,
) -> Result<BTreeSet<String>> {
    let search_space = collect_deps(session, universe, None, current_repo, stack)?;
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
