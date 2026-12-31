use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use std::mem;

#[derive(Debug, Clone)]
pub(super) enum QueryExpr {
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

/// Parses a `uquery`, `cquery`, or `aquery` expression string into a typed `QueryExpr`.
pub(super) fn parse_query(expr_str: &str, mode: &str) -> Result<QueryExpr> {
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
