use std::collections::BTreeMap;
use std::collections::HashSet;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

/// Value parsed by Weld's zero-dependency TOML subset parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TomlValue {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<TomlValue>),
    Table(BTreeMap<String, TomlValue>),
}

impl TomlValue {
    /// Returns this value as a string slice if it is `TomlValue::Str`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text.as_str()),
            _ => None,
        }
    }

    /// Returns this value as a boolean if it is `TomlValue::Bool`.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns this value as an array slice if it is `TomlValue::Array`.
    pub fn as_array(&self) -> Option<&[TomlValue]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// Returns this value as a table map if it is `TomlValue::Table`.
    pub fn as_table(&self) -> Option<&BTreeMap<String, TomlValue>> {
        match self {
            Self::Table(map) => Some(map),
            _ => None,
        }
    }
}

/// Parses a TOML document supporting tables, array-of-tables, inline tables, arrays,
/// dotted keys, basic/literal single- and multi-line strings, integers, booleans, and `#` comments.
pub fn parse_toml(input: &str) -> Result<BTreeMap<String, TomlValue>> {
    let mut parser = Parser::new(input);
    let mut root = BTreeMap::new();
    let mut tracker = TableTracker::default();
    let mut active_path: Vec<String> = Vec::new();
    let mut active_is_array = false;
    loop {
        parser.skip_ws_and_comments();
        if parser.is_eof() {
            return Ok(root);
        }
        if parser.peek_char() == Some('[') {
            let header_line = parser.line;
            let (path, is_array) = parser.parse_header()?;
            parser.expect_line_end()?;
            if is_array {
                ensure_array_table(&mut root, &mut tracker, &path, header_line)?;
            } else {
                ensure_table_path(&mut root, &mut tracker, &path, header_line)?;
            }
            active_path = path;
            active_is_array = is_array;
            continue;
        }
        let key_line = parser.line;
        let key_path = parser.parse_key_path()?;
        parser.skip_inline_ws();
        parser.expect_byte(b'=')?;
        parser.skip_inline_ws();
        let value = parser.parse_value()?;
        parser.expect_line_end()?;
        let (target, base_path) =
            walk_table(&mut root, &tracker, &active_path, active_is_array, key_line)?;
        insert_dotted_key(target, &mut tracker, &base_path, &key_path, value, key_line)?;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PathSeg {
    Key(String),
    Index(usize),
}

#[derive(Default)]
struct TableTracker {
    defined_tables: HashSet<Vec<PathSeg>>,
    array_tables: HashSet<Vec<PathSeg>>,
    dotted_tables: HashSet<Vec<PathSeg>>,
    inline_tables: HashSet<Vec<PathSeg>>,
}

struct ParsedValue {
    value: TomlValue,
    is_inline_table: bool,
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            line: 1,
        }
    }

    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek_char(), Some(' ' | '\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek_char() {
                Some(' ' | '\t' | '\r') => self.pos += 1,
                Some('\n') => {
                    self.pos += 1;
                    self.line += 1;
                }
                Some('#') => self.skip_comment(),
                _ => return,
            }
        }
    }

    fn skip_comment(&mut self) {
        while let Some(ch) = self.peek_char() {
            if ch == '\n' {
                return;
            }
            self.pos += ch.len_utf8();
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        if self.rest().as_bytes().first() == Some(&expected) {
            self.pos += 1;
            return Ok(());
        }
        bail!("line {}: expected '{}'", self.line, expected as char);
    }

    fn expect_line_end(&mut self) -> Result<()> {
        self.skip_inline_ws();
        if self.peek_char() == Some('#') {
            self.skip_comment();
        }
        match self.peek_char() {
            None => Ok(()),
            Some('\r') => {
                self.pos += 1;
                self.expect_byte(b'\n')?;
                self.line += 1;
                Ok(())
            }
            Some('\n') => {
                self.pos += 1;
                self.line += 1;
                Ok(())
            }
            Some(other) => bail!("line {}: unexpected character '{other}'", self.line),
        }
    }

    fn parse_header(&mut self) -> Result<(Vec<String>, bool)> {
        self.expect_byte(b'[')?;
        let is_array = self.peek_char() == Some('[');
        if is_array {
            self.pos += 1;
        }
        self.skip_inline_ws();
        let path = self.parse_key_path()?;
        self.skip_inline_ws();
        self.expect_byte(b']')?;
        if is_array {
            self.expect_byte(b']')?;
        }
        Ok((path, is_array))
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        loop {
            self.skip_inline_ws();
            keys.push(self.parse_single_key()?);
            self.skip_inline_ws();
            if self.peek_char() != Some('.') {
                return Ok(keys);
            }
            self.pos += 1;
        }
    }

    fn parse_single_key(&mut self) -> Result<String> {
        if self.rest().starts_with("\"\"\"") || self.rest().starts_with("'''") {
            bail!(
                "line {}: multiline strings cannot be used as keys",
                self.line
            );
        }
        match self.peek_char() {
            Some('"') => self.parse_basic_string(),
            Some('\'') => self.parse_literal_string(),
            Some(_) => self.parse_bare_key(),
            None => bail!("line {}: expected key", self.line),
        }
    }

    fn parse_bare_key(&mut self) -> Result<String> {
        let start = self.pos;
        while let Some(byte) = self.rest().as_bytes().first() {
            if byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            bail!("line {}: invalid bare key", self.line);
        }
        Ok(self.input[start..self.pos].to_string())
    }

    fn parse_value(&mut self) -> Result<ParsedValue> {
        let value = if self.rest().starts_with("\"\"\"") {
            TomlValue::Str(self.parse_multiline_basic_string()?)
        } else if self.rest().starts_with("'''") {
            TomlValue::Str(self.parse_multiline_literal_string()?)
        } else {
            match self.peek_char() {
                Some('"') => TomlValue::Str(self.parse_basic_string()?),
                Some('\'') => TomlValue::Str(self.parse_literal_string()?),
                Some('[') => self.parse_array()?,
                Some('{') => {
                    return Ok(ParsedValue {
                        value: self.parse_inline_table()?,
                        is_inline_table: true,
                    });
                }
                Some('t' | 'f') => self.parse_bool()?,
                Some(ch) if ch.is_ascii_digit() || ch == '-' || ch == '+' => self.parse_int()?,
                Some(ch) => bail!("line {}: unexpected value starting with '{ch}'", self.line),
                None => bail!("line {}: expected value, reached EOF", self.line),
            }
        };
        Ok(ParsedValue {
            value,
            is_inline_table: false,
        })
    }

    fn parse_basic_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(ch) = self.next_char() {
            match ch {
                '"' => return Ok(out),
                '\\' => out.push(self.parse_escape()?),
                '\n' | '\r' => bail!("line {}: unescaped newline in basic string", self.line),
                other => out.push(other),
            }
        }
        bail!("line {}: unterminated basic string", self.line)
    }

    fn parse_multiline_basic_string(&mut self) -> Result<String> {
        self.pos += 3;
        self.consume_optional_newline()?;
        let mut out = String::new();
        loop {
            if self.is_eof() {
                bail!("line {}: unterminated multiline basic string", self.line);
            }
            if let Some(extra) = self.consume_closing_quotes(b'"')? {
                for _ in 0..extra {
                    out.push('"');
                }
                return Ok(out);
            }
            let ch = self.next_char().expect("checked non-EOF");
            match ch {
                '\\' => {
                    if !self.skip_line_ending_escape()? {
                        out.push(self.parse_escape()?);
                    }
                }
                '\r' => {
                    self.expect_byte(b'\n')?;
                    self.line += 1;
                    out.push('\n');
                }
                '\n' => {
                    self.line += 1;
                    out.push('\n');
                }
                other => out.push(other),
            }
        }
    }

    fn parse_multiline_literal_string(&mut self) -> Result<String> {
        self.pos += 3;
        self.consume_optional_newline()?;
        let mut out = String::new();
        loop {
            if self.is_eof() {
                bail!("line {}: unterminated multiline literal string", self.line);
            }
            if let Some(extra) = self.consume_closing_quotes(b'\'')? {
                for _ in 0..extra {
                    out.push('\'');
                }
                return Ok(out);
            }
            let ch = self.next_char().expect("checked non-EOF");
            match ch {
                '\r' => {
                    self.expect_byte(b'\n')?;
                    self.line += 1;
                    out.push('\n');
                }
                '\n' => {
                    self.line += 1;
                    out.push('\n');
                }
                other => out.push(other),
            }
        }
    }

    fn consume_optional_newline(&mut self) -> Result<()> {
        if self.rest().starts_with("\r\n") {
            self.pos += 2;
            self.line += 1;
        } else if self.rest().starts_with('\n') {
            self.pos += 1;
            self.line += 1;
        }
        Ok(())
    }

    fn consume_closing_quotes(&mut self, quote: u8) -> Result<Option<usize>> {
        let count = self
            .rest()
            .bytes()
            .take_while(|byte| *byte == quote)
            .count();
        if count < 3 {
            return Ok(None);
        }
        if count > 5 {
            bail!(
                "line {}: too many consecutive quotes in multiline string",
                self.line
            );
        }
        self.pos += count;
        Ok(Some(count - 3))
    }

    fn skip_line_ending_escape(&mut self) -> Result<bool> {
        let saved = self.pos;
        self.skip_inline_ws();
        let has_newline = self.rest().starts_with("\r\n") || self.rest().starts_with('\n');
        if !has_newline {
            self.pos = saved;
            return Ok(false);
        }
        while let Some(ch) = self.peek_char() {
            match ch {
                ' ' | '\t' | '\r' => self.pos += 1,
                '\n' => {
                    self.pos += 1;
                    self.line += 1;
                }
                _ => return Ok(true),
            }
        }
        Ok(true)
    }

    fn parse_escape(&mut self) -> Result<char> {
        let Some(code) = self.next_char() else {
            bail!("line {}: unterminated escape sequence", self.line);
        };
        match code {
            '"' => Ok('"'),
            '\\' => Ok('\\'),
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'b' => Ok('\u{0008}'),
            'f' => Ok('\u{000C}'),
            'u' => self.parse_unicode_escape(4),
            'U' => self.parse_unicode_escape(8),
            other => bail!("line {}: invalid escape '\\{other}'", self.line),
        }
    }

    fn parse_unicode_escape(&mut self, digits: usize) -> Result<char> {
        let end = self.pos + digits;
        if end > self.input.len() || !self.input.is_char_boundary(end) {
            bail!("line {}: truncated unicode escape", self.line);
        }
        let hex = &self.input[self.pos..end];
        self.pos = end;
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| anyhow!("line {}: invalid unicode escape '\\u{hex}'", self.line))?;
        char::from_u32(code)
            .ok_or_else(|| anyhow!("line {}: invalid unicode scalar U+{code:X}", self.line))
    }

    fn parse_literal_string(&mut self) -> Result<String> {
        self.expect_byte(b'\'')?;
        let start = self.pos;
        while let Some(ch) = self.peek_char() {
            if ch == '\'' {
                let text = self.input[start..self.pos].to_string();
                self.pos += 1;
                return Ok(text);
            }
            if ch == '\n' || ch == '\r' {
                bail!("line {}: unescaped newline in literal string", self.line);
            }
            self.pos += ch.len_utf8();
        }
        bail!("line {}: unterminated literal string", self.line)
    }

    fn parse_array(&mut self) -> Result<TomlValue> {
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek_char() == Some(']') {
                self.pos += 1;
                return Ok(TomlValue::Array(items));
            }
            items.push(self.parse_value()?.value);
            self.skip_ws_and_comments();
            match self.peek_char() {
                Some(',') => self.pos += 1,
                Some(']') => {
                    self.pos += 1;
                    return Ok(TomlValue::Array(items));
                }
                _ => bail!("line {}: expected ',' or ']' in array", self.line),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<TomlValue> {
        self.expect_byte(b'{')?;
        let mut map = BTreeMap::new();
        let mut tracker = TableTracker::default();
        loop {
            self.skip_inline_ws();
            if self.peek_char() == Some('}') {
                self.pos += 1;
                return Ok(TomlValue::Table(map));
            }
            let key_line = self.line;
            let key_path = self.parse_key_path()?;
            self.skip_inline_ws();
            self.expect_byte(b'=')?;
            self.skip_inline_ws();
            let value = self.parse_value()?;
            insert_dotted_key(&mut map, &mut tracker, &[], &key_path, value, key_line)?;
            self.skip_inline_ws();
            match self.peek_char() {
                Some(',') => self.pos += 1,
                Some('}') => {
                    self.pos += 1;
                    return Ok(TomlValue::Table(map));
                }
                _ => bail!("line {}: expected ',' or '}}' in inline table", self.line),
            }
        }
    }

    fn parse_bool(&mut self) -> Result<TomlValue> {
        if self.rest().starts_with("true") {
            self.pos += 4;
            return Ok(TomlValue::Bool(true));
        }
        if self.rest().starts_with("false") {
            self.pos += 5;
            return Ok(TomlValue::Bool(false));
        }
        bail!("line {}: invalid boolean literal", self.line)
    }

    fn parse_int(&mut self) -> Result<TomlValue> {
        let start = self.pos;
        if matches!(self.peek_char(), Some('-' | '+')) {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(byte) = self.rest().as_bytes().first() {
            if byte.is_ascii_digit() || *byte == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let digits = &self.input[digits_start..self.pos];
        if digits.is_empty()
            || digits.starts_with('_')
            || digits.ends_with('_')
            || digits.contains("__")
        {
            bail!(
                "line {}: invalid integer '{}'",
                self.line,
                &self.input[start..self.pos]
            );
        }
        let clean_digits = digits.replace('_', "");
        if clean_digits.len() > 1 && clean_digits.starts_with('0') {
            bail!(
                "line {}: leading zeros not allowed in integer '{}'",
                self.line,
                &self.input[start..self.pos]
            );
        }
        let sign = &self.input[start..digits_start];
        let raw = format!("{sign}{clean_digits}");
        let value = raw
            .parse::<i64>()
            .map_err(|_| anyhow!("line {}: invalid integer '{raw}'", self.line))?;
        Ok(TomlValue::Int(value))
    }
}

fn ensure_table_path(
    root: &mut BTreeMap<String, TomlValue>,
    tracker: &mut TableTracker,
    path: &[String],
    line: usize,
) -> Result<()> {
    let (_, tracked_path) = walk_or_create_table(root, tracker, path, line)?;
    if tracker.defined_tables.contains(&tracked_path) {
        bail!("line {line}: duplicate table '{}'", path.join("."));
    }
    if tracker.array_tables.contains(&tracked_path) {
        bail!(
            "line {line}: cannot reopen array of tables '{}' as a table",
            path.join(".")
        );
    }
    if tracker.dotted_tables.contains(&tracked_path) {
        bail!(
            "line {line}: cannot reopen dotted table '{}'",
            path.join(".")
        );
    }
    if tracker.inline_tables.contains(&tracked_path) {
        bail!(
            "line {line}: cannot mutate inline table '{}'",
            path.join(".")
        );
    }
    tracker.defined_tables.insert(tracked_path);
    Ok(())
}

fn ensure_array_table(
    root: &mut BTreeMap<String, TomlValue>,
    tracker: &mut TableTracker,
    path: &[String],
    line: usize,
) -> Result<()> {
    let Some((last, prefix)) = path.split_last() else {
        bail!("line {line}: empty array-of-tables header");
    };
    let (current, mut array_path) = walk_or_create_table(root, tracker, prefix, line)?;
    array_path.push(PathSeg::Key(last.clone()));
    if current.contains_key(last) && !tracker.array_tables.contains(&array_path) {
        bail!("line {line}: '{last}' is already defined and not an array of tables");
    }
    let array_entry = current
        .entry(last.clone())
        .or_insert_with(|| TomlValue::Array(Vec::new()));
    let TomlValue::Array(items) = array_entry else {
        bail!("line {line}: '{last}' is already defined and not an array of tables");
    };
    tracker.array_tables.insert(array_path);
    items.push(TomlValue::Table(BTreeMap::new()));
    Ok(())
}

fn walk_or_create_table<'a>(
    root: &'a mut BTreeMap<String, TomlValue>,
    tracker: &TableTracker,
    path: &[String],
    line: usize,
) -> Result<(&'a mut BTreeMap<String, TomlValue>, Vec<PathSeg>)> {
    let mut current = root;
    let mut tracked = Vec::with_capacity(path.len());
    for segment in path {
        tracked.push(PathSeg::Key(segment.clone()));
        if tracker.inline_tables.contains(&tracked) {
            bail!("line {line}: cannot mutate inline table '{segment}'");
        }
        let entry = current
            .entry(segment.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        current = step_into_table_entry(entry, segment, &mut tracked, false, tracker, line)?;
    }
    Ok((current, tracked))
}

fn walk_table<'a>(
    root: &'a mut BTreeMap<String, TomlValue>,
    tracker: &TableTracker,
    path: &[String],
    is_array: bool,
    line: usize,
) -> Result<(&'a mut BTreeMap<String, TomlValue>, Vec<PathSeg>)> {
    let mut current = root;
    let mut tracked = Vec::with_capacity(path.len());
    for (idx, segment) in path.iter().enumerate() {
        tracked.push(PathSeg::Key(segment.clone()));
        let force_array = idx + 1 == path.len() && is_array;
        let entry = current
            .get_mut(segment)
            .ok_or_else(|| anyhow!("line {line}: missing table '{segment}'"))?;
        current = step_into_table_entry(entry, segment, &mut tracked, force_array, tracker, line)?;
    }
    Ok((current, tracked))
}

fn step_into_table_entry<'a>(
    entry: &'a mut TomlValue,
    segment: &str,
    tracked: &mut Vec<PathSeg>,
    force_array: bool,
    tracker: &TableTracker,
    line: usize,
) -> Result<&'a mut BTreeMap<String, TomlValue>> {
    match entry {
        TomlValue::Table(map) if !force_array => Ok(map),
        TomlValue::Array(items) if tracker.array_tables.contains(tracked) => {
            let Some((last_idx, last)) = items.len().checked_sub(1).zip(items.last_mut()) else {
                bail!("line {line}: '{segment}' does not contain tables");
            };
            let TomlValue::Table(map) = last else {
                bail!("line {line}: '{segment}' does not contain tables");
            };
            tracked.push(PathSeg::Index(last_idx));
            Ok(map)
        }
        _ => bail!("line {line}: '{segment}' is already defined and not a table"),
    }
}

fn insert_dotted_key(
    table: &mut BTreeMap<String, TomlValue>,
    tracker: &mut TableTracker,
    base_path: &[PathSeg],
    path: &[String],
    parsed: ParsedValue,
    line: usize,
) -> Result<()> {
    let Some((leaf, prefix)) = path.split_last() else {
        bail!("line {line}: empty key");
    };
    let mut current = table;
    let mut tracked = base_path.to_vec();
    for segment in prefix {
        tracked.push(PathSeg::Key(segment.clone()));
        if tracker.inline_tables.contains(&tracked) {
            bail!("line {line}: cannot mutate inline table '{segment}'");
        }
        if !current.contains_key(segment) {
            tracker.dotted_tables.insert(tracked.clone());
            current.insert(segment.clone(), TomlValue::Table(BTreeMap::new()));
        }
        let TomlValue::Table(map) = current.get_mut(segment).expect("inserted above") else {
            bail!("line {line}: cannot index scalar key '{segment}'");
        };
        current = map;
    }
    tracked.push(PathSeg::Key(leaf.clone()));
    if current.contains_key(leaf) {
        bail!("line {line}: duplicate key '{leaf}'");
    }
    if parsed.is_inline_table {
        tracker.inline_tables.insert(tracked);
    }
    current.insert(leaf.clone(), parsed.value);
    Ok(())
}
