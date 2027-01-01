use std::fmt;
use std::mem;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word { text: String, quoted: bool },
    LParen,
    RParen,
    Comma,
    Plus,
    Minus,
    Caret,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Word { text, .. } => write!(f, "{text}"),
            Self::LParen => f.write_str("("),
            Self::RParen => f.write_str(")"),
            Self::Comma => f.write_str(","),
            Self::Plus => f.write_str("+"),
            Self::Minus => f.write_str("-"),
            Self::Caret => f.write_str("^"),
        }
    }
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
    tokens: &'a [Token],
    pos: usize,
    mode: &'a str,
}

impl Parser<'_> {
    fn parse_expr(&mut self) -> Result<QueryExpr> {
        let mut left = self.parse_intersect()?;
        while let Some(op) = self.peek() {
            match op {
                Token::Plus => {
                    self.pos += 1;
                    let right = self.parse_intersect()?;
                    left = QueryExpr::Union(Box::new(left), Box::new(right));
                }
                Token::Minus => {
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
        while matches!(self.peek(), Some(Token::Caret)) {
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
            .clone();
        if token == Token::LParen {
            let inner = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            return Ok(inner);
        }
        let Token::Word { text, quoted } = token else {
            bail!("unexpected token '{token}' in query expression");
        };
        if quoted || !matches!(self.peek(), Some(Token::LParen)) {
            return Ok(QueryExpr::Pattern(text));
        }
        self.expect(&Token::LParen)?;
        match text.as_str() {
            "set" => self.parse_set(),
            "deps" => {
                let inner = self.parse_expr()?;
                let depth = self.parse_optional_depth()?;
                self.expect(&Token::RParen)?;
                Ok(QueryExpr::Deps(Box::new(inner), depth))
            }
            "rdeps" => {
                let universe = self.parse_expr()?;
                self.expect(&Token::Comma)?;
                let target = self.parse_expr()?;
                let depth = self.parse_optional_depth()?;
                self.expect(&Token::RParen)?;
                Ok(QueryExpr::Rdeps(
                    Box::new(universe),
                    Box::new(target),
                    depth,
                ))
            }
            "kind" => {
                let pattern = self.expect_word("kind() expects pattern argument")?;
                self.expect(&Token::Comma)?;
                let inner = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(QueryExpr::Kind(pattern, Box::new(inner)))
            }
            "inputs" if self.mode == "aquery" => {
                let inner = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(QueryExpr::Inputs(Box::new(inner)))
            }
            "outputs" if self.mode == "aquery" => {
                let inner = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(QueryExpr::Outputs(Box::new(inner)))
            }
            other @ ("inputs" | "outputs") => {
                bail!("'{other}()' is only supported in aquery, not {}", self.mode)
            }
            other => bail!("unknown {} function '{other}'", self.mode),
        }
    }

    fn parse_set(&mut self) -> Result<QueryExpr> {
        let mut items = Vec::new();
        loop {
            match self.next() {
                None => bail!("unterminated set(...)"),
                Some(Token::RParen) => return Ok(QueryExpr::Set(items)),
                Some(Token::Comma) => continue,
                Some(Token::Word { text, .. }) => items.push(text.clone()),
                Some(other) => bail!("unexpected token '{other}' in set(...)"),
            }
        }
    }

    fn parse_optional_depth(&mut self) -> Result<Option<usize>> {
        if !matches!(self.peek(), Some(Token::Comma)) {
            return Ok(None);
        }
        self.pos += 1;
        let raw = self.expect_word("expected numeric depth after ','")?;
        let depth = raw
            .parse::<usize>()
            .map_err(|_| anyhow!("invalid depth '{raw}': expected non-negative integer"))?;
        Ok(Some(depth))
    }

    fn expect_word(&mut self, missing_message: &str) -> Result<String> {
        match self.next() {
            Some(Token::Word { text, .. }) => Ok(text.clone()),
            Some(other) => bail!("expected word, got '{other}' in query"),
            None => bail!("{missing_message}"),
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &Token) -> Result<()> {
        match self.next() {
            Some(actual) if actual == expected => Ok(()),
            Some(actual) => bail!("expected '{expected}', got '{actual}' in query"),
            None => bail!("expected '{expected}', reached end of query"),
        }
    }
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut prev_was_closing = false;
    let chars: Vec<char> = input.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
                tokens.push(Token::Word {
                    text: mem::take(&mut current),
                    quoted: true,
                });
                prev_was_closing = true;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            flush_word(&mut tokens, &mut current);
            quote = Some(ch);
            prev_was_closing = false;
            continue;
        }
        if ch.is_whitespace() {
            flush_word(&mut tokens, &mut current);
            prev_was_closing = false;
            continue;
        }
        if let Some(delim) = match ch {
            '(' => Some(Token::LParen),
            ')' => Some(Token::RParen),
            ',' => Some(Token::Comma),
            _ => None,
        } {
            flush_word(&mut tokens, &mut current);
            tokens.push(delim);
            prev_was_closing = ch == ')';
            continue;
        }
        if let Some(op) = match ch {
            '+' => Some(Token::Plus),
            '-' => Some(Token::Minus),
            '^' => Some(Token::Caret),
            _ => None,
        } {
            let prev_is_ws = idx > 0 && chars[idx - 1].is_whitespace();
            let prev_delim = current.is_empty()
                && (idx == 0 || prev_was_closing || is_operator_delim(chars[idx - 1]));
            let next_delim = idx + 1 == chars.len() || is_operator_delim(chars[idx + 1]);
            // Keep '-' inside unquoted labels while allowing operators directly before labels or calls.
            if prev_delim && (prev_was_closing || prev_is_ws || next_delim) {
                tokens.push(op);
                prev_was_closing = false;
                continue;
            }
        }
        current.push(ch);
        prev_was_closing = false;
    }
    if quote.is_some() {
        bail!("unterminated quote in query expression");
    }
    flush_word(&mut tokens, &mut current);
    Ok(tokens)
}

fn flush_word(tokens: &mut Vec<Token>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(Token::Word {
            text: mem::take(current),
            quoted: false,
        });
    }
}

fn is_operator_delim(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '(' | ')' | ',')
}
