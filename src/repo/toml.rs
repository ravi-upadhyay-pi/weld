use std::collections::BTreeMap;
use std::str;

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

    /// Returns this value as an integer if it is `TomlValue::Int`.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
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
/// dotted keys, basic and literal strings, integers, booleans, and `#` comments.
pub fn parse_toml(input: &str) -> Result<BTreeMap<String, TomlValue>> {
    let mut parser = Parser::new(input);
    let mut root = BTreeMap::new();
    let mut active_path: Vec<String> = Vec::new();
    let mut active_is_array = false;
    loop {
        parser.skip_ws_and_comments(true);
        if parser.is_eof() {
            return Ok(root);
        }
        if parser.peek() == Some('[') {
            let (path, is_array) = parser.parse_header()?;
            if is_array {
                ensure_array_table(&mut root, &path, parser.line)?;
            } else {
                ensure_table_path(&mut root, &path, parser.line)?;
            }
            active_path = path;
            active_is_array = is_array;
            parser.expect_line_end()?;
            continue;
        }
        let key_path = parser.parse_key_path()?;
        parser.skip_inline_ws();
        parser.expect_byte(b'=')?;
        parser.skip_inline_ws();
        let value = parser.parse_value()?;
        parser.expect_line_end()?;
        let target = resolve_target_table(&mut root, &active_path, active_is_array, parser.line)?;
        insert_dotted_key(target, &key_path, value, parser.line)?;
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<char> {
        self.bytes.get(self.pos).map(|b| *b as char)
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_ws_and_comments(&mut self, allow_newlines: bool) {
        loop {
            match self.bytes.get(self.pos) {
                Some(b' ' | b'\t' | b'\r') => self.pos += 1,
                Some(b'\n') if allow_newlines => {
                    self.pos += 1;
                    self.line += 1;
                }
                Some(b'#') => {
                    while !self.is_eof() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => return,
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            return Ok(());
        }
        bail!("line {}: expected '{}'", self.line, expected as char);
    }

    fn expect_line_end(&mut self) -> Result<()> {
        self.skip_inline_ws();
        if self.peek() == Some('#') {
            while !self.is_eof() && self.bytes[self.pos] != b'\n' {
                self.pos += 1;
            }
        }
        match self.bytes.get(self.pos) {
            None => Ok(()),
            Some(b'\r') => {
                self.pos += 1;
                self.expect_byte(b'\n')?;
                self.line += 1;
                Ok(())
            }
            Some(b'\n') => {
                self.pos += 1;
                self.line += 1;
                Ok(())
            }
            Some(other) => bail!(
                "line {}: unexpected character '{}'",
                self.line,
                *other as char
            ),
        }
    }

    fn parse_header(&mut self) -> Result<(Vec<String>, bool)> {
        self.expect_byte(b'[')?;
        let is_array = self.peek() == Some('[');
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
            if self.peek() != Some('.') {
                return Ok(keys);
            }
            self.pos += 1;
        }
    }

    fn parse_single_key(&mut self) -> Result<String> {
        match self.peek() {
            Some('"') => self.parse_basic_string(),
            Some('\'') => self.parse_literal_string(),
            Some(_) => self.parse_bare_key(),
            None => bail!("line {}: expected key", self.line),
        }
    }

    fn parse_bare_key(&mut self) -> Result<String> {
        let start = self.pos;
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            bail!("line {}: invalid bare key", self.line);
        }
        Ok(str::from_utf8(&self.bytes[start..self.pos])?.to_string())
    }

    fn parse_value(&mut self) -> Result<TomlValue> {
        match self.peek() {
            Some('"') => Ok(TomlValue::Str(self.parse_basic_string()?)),
            Some('\'') => Ok(TomlValue::Str(self.parse_literal_string()?)),
            Some('[') => self.parse_array(),
            Some('{') => self.parse_inline_table(),
            Some('t' | 'f') => self.parse_bool(),
            Some(ch) if ch.is_ascii_digit() || ch == '-' || ch == '+' => self.parse_int(),
            Some(ch) => bail!("line {}: unexpected value starting with '{ch}'", self.line),
            None => bail!("line {}: expected value, reached EOF", self.line),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(&byte) = self.bytes.get(self.pos) {
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => out.push(self.parse_escape()?),
                b'\n' => bail!("line {}: unescaped newline in basic string", self.line),
                _ => out.push(self.decode_utf8_char(byte)?),
            }
        }
        bail!("line {}: unterminated basic string", self.line)
    }

    fn parse_escape(&mut self) -> Result<char> {
        let Some(&code) = self.bytes.get(self.pos) else {
            bail!("line {}: unterminated escape sequence", self.line);
        };
        self.pos += 1;
        match code {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
            b'b' => Ok('\u{0008}'),
            b'f' => Ok('\u{000C}'),
            b'u' => self.parse_unicode_escape(4),
            b'U' => self.parse_unicode_escape(8),
            other => bail!("line {}: invalid escape '\\{}'", self.line, other as char),
        }
    }

    fn parse_unicode_escape(&mut self, digits: usize) -> Result<char> {
        let end = self.pos + digits;
        if end > self.bytes.len() {
            bail!("line {}: truncated unicode escape", self.line);
        }
        let hex = str::from_utf8(&self.bytes[self.pos..end])?;
        self.pos = end;
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| anyhow!("line {}: invalid unicode escape '\\u{hex}'", self.line))?;
        char::from_u32(code)
            .ok_or_else(|| anyhow!("line {}: invalid unicode scalar U+{code:X}", self.line))
    }

    fn decode_utf8_char(&mut self, first: u8) -> Result<char> {
        if first.is_ascii() {
            return Ok(first as char);
        }
        let width = if first & 0b1110_0000 == 0b1100_0000 {
            2
        } else if first & 0b1111_0000 == 0b1110_0000 {
            3
        } else {
            4
        };
        let start = self.pos - 1;
        let end = start + width;
        if end > self.bytes.len() {
            bail!("line {}: truncated UTF-8 sequence", self.line);
        }
        let text = str::from_utf8(&self.bytes[start..end])?;
        self.pos = end;
        Ok(text.chars().next().expect("non-empty UTF-8 slice"))
    }

    fn parse_literal_string(&mut self) -> Result<String> {
        self.expect_byte(b'\'')?;
        let start = self.pos;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte == b'\'' {
                let text = str::from_utf8(&self.bytes[start..self.pos])?.to_string();
                self.pos += 1;
                return Ok(text);
            }
            if byte == b'\n' {
                bail!("line {}: unescaped newline in literal string", self.line);
            }
            self.pos += 1;
        }
        bail!("line {}: unterminated literal string", self.line)
    }

    fn parse_array(&mut self) -> Result<TomlValue> {
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments(true);
            if self.peek() == Some(']') {
                self.pos += 1;
                return Ok(TomlValue::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws_and_comments(true);
            match self.peek() {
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
        loop {
            self.skip_inline_ws();
            if self.peek() == Some('}') {
                self.pos += 1;
                return Ok(TomlValue::Table(map));
            }
            let key_path = self.parse_key_path()?;
            self.skip_inline_ws();
            self.expect_byte(b'=')?;
            self.skip_inline_ws();
            let value = self.parse_value()?;
            insert_dotted_key(&mut map, &key_path, value, self.line)?;
            self.skip_inline_ws();
            match self.peek() {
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
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            return Ok(TomlValue::Bool(true));
        }
        if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            return Ok(TomlValue::Bool(false));
        }
        bail!("line {}: invalid boolean literal", self.line)
    }

    fn parse_int(&mut self) -> Result<TomlValue> {
        let start = self.pos;
        if matches!(self.peek(), Some('-' | '+')) {
            self.pos += 1;
        }
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_digit() || byte == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = str::from_utf8(&self.bytes[start..self.pos])?.replace('_', "");
        let value = raw
            .parse::<i64>()
            .map_err(|_| anyhow!("line {}: invalid integer '{raw}'", self.line))?;
        Ok(TomlValue::Int(value))
    }
}

fn ensure_table_path(
    root: &mut BTreeMap<String, TomlValue>,
    path: &[String],
    line: usize,
) -> Result<()> {
    walk_or_create_table(root, path, line)?;
    Ok(())
}

fn ensure_array_table(
    root: &mut BTreeMap<String, TomlValue>,
    path: &[String],
    line: usize,
) -> Result<()> {
    let Some((last, prefix)) = path.split_last() else {
        bail!("line {line}: empty array-of-tables header");
    };
    let current = walk_or_create_table(root, prefix, line)?;
    let array_entry = current
        .entry(last.clone())
        .or_insert_with(|| TomlValue::Array(Vec::new()));
    let TomlValue::Array(items) = array_entry else {
        bail!("line {line}: '{last}' is already defined and not an array of tables");
    };
    items.push(TomlValue::Table(BTreeMap::new()));
    Ok(())
}

fn walk_or_create_table<'a>(
    root: &'a mut BTreeMap<String, TomlValue>,
    path: &[String],
    line: usize,
) -> Result<&'a mut BTreeMap<String, TomlValue>> {
    let mut current = root;
    for segment in path {
        let entry = current
            .entry(segment.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        current = match entry {
            TomlValue::Table(map) => map,
            TomlValue::Array(items) => match items.last_mut() {
                Some(TomlValue::Table(map)) => map,
                _ => bail!("line {line}: '{segment}' is not a table"),
            },
            _ => bail!("line {line}: '{segment}' is already defined as a scalar"),
        };
    }
    Ok(current)
}

fn resolve_target_table<'a>(
    root: &'a mut BTreeMap<String, TomlValue>,
    path: &[String],
    is_array: bool,
    line: usize,
) -> Result<&'a mut BTreeMap<String, TomlValue>> {
    let mut current = root;
    for (idx, segment) in path.iter().enumerate() {
        let is_last = idx + 1 == path.len();
        let entry = current
            .get_mut(segment)
            .ok_or_else(|| anyhow!("line {line}: missing table '{segment}'"))?;
        current = match entry {
            TomlValue::Table(map) if !(is_last && is_array) => map,
            TomlValue::Array(items) => match items.last_mut() {
                Some(TomlValue::Table(map)) => map,
                _ => bail!("line {line}: '{segment}' does not contain tables"),
            },
            _ => bail!("line {line}: '{segment}' is not a table"),
        };
    }
    Ok(current)
}

fn insert_dotted_key(
    table: &mut BTreeMap<String, TomlValue>,
    path: &[String],
    value: TomlValue,
    line: usize,
) -> Result<()> {
    let Some((leaf, prefix)) = path.split_last() else {
        bail!("line {line}: empty key");
    };
    let mut current = table;
    for segment in prefix {
        let entry = current
            .entry(segment.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        let TomlValue::Table(map) = entry else {
            bail!("line {line}: cannot index scalar key '{segment}'");
        };
        current = map;
    }
    if current.contains_key(leaf) {
        bail!("line {line}: duplicate key '{leaf}'");
    }
    current.insert(leaf.clone(), value);
    Ok(())
}
