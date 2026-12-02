// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `json.dumps`/`json.dump` and `json.loads`/`json.load` over [`PyValue`].
//!
//! Output is byte-identical to Python's encoder (separators, `ensure_ascii` escapes,
//! `NaN`/`Infinity`, key conversion, `sort_keys`), and decode errors carry Python's
//! `JSONDecodeError` text from the C scanner (`_json.c`), e.g.
//! `Expecting value: line 1 column 1 (char 0)`.

use crate::py_fmt::float_repr;
use crate::value::{PyDict, PyKey, PyValue};
use std::fmt::Write as _;

/// Python's maximum nesting before `RecursionError` (default recursion limit 1000;
/// the C scanner/encoder recurse once per container level).
const MAX_DEPTH: usize = 990;

/// `indent=` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Indent {
    Spaces(usize),
    Text(String),
}

/// Keyword arguments of `json.dumps` that CPACT uses.
#[derive(Debug, Clone)]
pub struct DumpOptions {
    pub indent: Option<Indent>,
    pub ensure_ascii: bool,
    pub sort_keys: bool,
    /// `(item_separator, key_separator)`; `None` = Python's default for the indent.
    pub separators: Option<(String, String)>,
    pub allow_nan: bool,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self { indent: None, ensure_ascii: true, sort_keys: false, separators: None, allow_nan: true }
    }
}

impl DumpOptions {
    /// `indent=n` with every other argument defaulted.
    #[must_use]
    pub fn indent(n: usize) -> Self {
        Self { indent: Some(Indent::Spaces(n)), ..Self::default() }
    }
}

/// Errors `json.dumps` raises; `Display` equals Python's `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    /// `TypeError`.
    #[error("{0}")]
    Type(String),
    /// `ValueError` (non-finite float with `allow_nan=False`).
    #[error("{0}")]
    Value(String),
    /// `RecursionError`.
    #[error("maximum recursion depth exceeded while encoding a JSON object")]
    Recursion,
}

/// `json.dumps(value, **options)`.
///
/// # Errors
/// The `TypeError`/`ValueError`/`RecursionError` Python raises for the same value.
pub fn dumps(value: &PyValue, options: &DumpOptions) -> Result<String, EncodeError> {
    let indent = match &options.indent {
        None => None,
        Some(Indent::Spaces(n)) => Some(" ".repeat(*n)),
        Some(Indent::Text(t)) => Some(t.clone()),
    };
    let (item_sep, key_sep) = match &options.separators {
        Some((i, k)) => (i.clone(), k.clone()),
        None if indent.is_some() => (",".to_owned(), ": ".to_owned()),
        None => (", ".to_owned(), ": ".to_owned()),
    };
    let mut enc = Encoder { options, indent, item_sep, key_sep, out: String::new() };
    enc.value(value, 0)?;
    Ok(enc.out)
}

struct Encoder<'a> {
    options: &'a DumpOptions,
    indent: Option<String>,
    item_sep: String,
    key_sep: String,
    out: String,
}

impl Encoder<'_> {
    fn newline(&mut self, level: usize) {
        if let Some(ind) = &self.indent {
            self.out.push('\n');
            for _ in 0..level {
                self.out.push_str(ind);
            }
        }
    }

    fn separator(&mut self, level: usize) {
        self.out.push_str(&self.item_sep);
        self.newline(level);
    }

    fn float(&self, f: f64) -> Result<String, EncodeError> {
        if f.is_finite() {
            return Ok(float_repr(f));
        }
        if !self.options.allow_nan {
            return Err(EncodeError::Value("Out of range float values are not JSON compliant".to_owned()));
        }
        Ok(if f.is_nan() { "NaN" } else if f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned())
    }

    fn value(&mut self, v: &PyValue, level: usize) -> Result<(), EncodeError> {
        match v {
            PyValue::None => self.out.push_str("null"),
            PyValue::Bool(true) => self.out.push_str("true"),
            PyValue::Bool(false) => self.out.push_str("false"),
            PyValue::Int(i) => {
                let _ = write!(self.out, "{i}");
            }
            PyValue::BigInt(d) => self.out.push_str(d),
            PyValue::Float(f) => {
                let s = self.float(*f)?;
                self.out.push_str(&s);
            }
            PyValue::Str(s) => encode_str(&mut self.out, s, self.options.ensure_ascii),
            PyValue::List(items) | PyValue::Tuple(items) => self.list(items, level)?,
            PyValue::Dict(d) => self.dict(d, level)?,
            PyValue::Date(_) | PyValue::DateTime(_) => {
                return Err(EncodeError::Type(format!("Object of type {} is not JSON serializable", v.type_name())));
            }
        }
        Ok(())
    }

    fn list(&mut self, items: &[PyValue], level: usize) -> Result<(), EncodeError> {
        if items.is_empty() {
            self.out.push_str("[]");
            return Ok(());
        }
        let inner = level.saturating_add(1);
        if inner > MAX_DEPTH {
            return Err(EncodeError::Recursion);
        }
        self.out.push('[');
        self.newline(inner);
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.separator(inner);
            }
            self.value(item, inner)?;
        }
        self.newline(level);
        self.out.push(']');
        Ok(())
    }

    fn key(&self, k: &PyKey) -> Result<String, EncodeError> {
        Ok(match &k.0 {
            PyValue::Str(s) => s.clone(),
            PyValue::Float(f) => self.float(*f)?,
            PyValue::Bool(true) => "true".to_owned(),
            PyValue::Bool(false) => "false".to_owned(),
            PyValue::None => "null".to_owned(),
            PyValue::Int(i) => i.to_string(),
            PyValue::BigInt(d) => d.clone(),
            other => {
                return Err(EncodeError::Type(format!(
                    "keys must be str, int, float, bool or None, not {}",
                    other.type_name()
                )));
            }
        })
    }

    fn dict(&mut self, d: &PyDict, level: usize) -> Result<(), EncodeError> {
        if d.is_empty() {
            self.out.push_str("{}");
            return Ok(());
        }
        let inner = level.saturating_add(1);
        if inner > MAX_DEPTH {
            return Err(EncodeError::Recursion);
        }
        let mut items: Vec<(&PyKey, &PyValue)> = d.iter().collect();
        if self.options.sort_keys {
            sort_items(&mut items)?;
        }
        self.out.push('{');
        self.newline(inner);
        for (i, (k, v)) in items.into_iter().enumerate() {
            if i > 0 {
                self.separator(inner);
            }
            let key = self.key(k)?;
            encode_str(&mut self.out, &key, self.options.ensure_ascii);
            self.out.push_str(&self.key_sep);
            self.value(v, inner)?;
        }
        self.newline(level);
        self.out.push('}');
        Ok(())
    }
}

/// `sorted(dct.items())`: keys of one comparable kind, else Python's `TypeError`.
fn sort_items(items: &mut [(&PyKey, &PyValue)]) -> Result<(), EncodeError> {
    let kind = |k: &PyKey| match &k.0 {
        PyValue::Str(_) => "str",
        PyValue::Int(_) | PyValue::Bool(_) | PyValue::Float(_) => "number",
        other => other.type_name(),
    };
    if let Some(((first, _), rest)) = items.split_first() {
        let want = kind(first);
        if let Some((odd, _)) = rest.iter().find(|(k, _)| kind(k) != want) {
            return Err(EncodeError::Type(format!(
                "'<' not supported between instances of '{}' and '{}'",
                odd.0.type_name(),
                first.0.type_name()
            )));
        }
        if !matches!(want, "str" | "number") {
            return Err(EncodeError::Type(format!(
                "'<' not supported between instances of '{0}' and '{0}'",
                first.0.type_name()
            )));
        }
    }
    let num = |v: &PyValue| match v {
        PyValue::Int(i) => *i as f64,
        PyValue::Bool(b) => f64::from(u8::from(*b)),
        PyValue::Float(f) => *f,
        _ => 0.0,
    };
    items.sort_by(|(a, _), (b, _)| match (&a.0, &b.0) {
        (PyValue::Str(x), PyValue::Str(y)) => x.cmp(y),
        (x, y) => num(x).partial_cmp(&num(y)).unwrap_or(std::cmp::Ordering::Equal),
    });
    Ok(())
}

/// `json.encoder.(py_)encode_basestring(_ascii)`.
fn encode_str(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c if ensure_ascii && !(' '..='~').contains(&c) => {
                let mut buf = [0_u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `json.JSONDecodeError`; `Display` equals `str(err)`. Positions are code points.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{msg}: line {lineno} column {colno} (char {pos})")]
pub struct JsonDecodeError {
    pub msg: &'static str,
    pub pos: usize,
    pub lineno: usize,
    pub colno: usize,
}

/// Errors `json.loads` raises.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error(transparent)]
    Json(#[from] JsonDecodeError),
    /// `RecursionError` from the C scanner.
    #[error("maximum recursion depth exceeded while decoding a JSON {0} from a unicode string")]
    Recursion(&'static str),
}

/// `json.loads(text)`.
///
/// Lone surrogates from `\ud800`-style escapes cannot live in a Rust `String`; they
/// decode to U+FFFD (Python keeps the surrogate). UNVERIFIED difference.
///
/// # Errors
/// Python's `JSONDecodeError` (or `RecursionError`) for the same text.
pub fn loads(text: &str) -> Result<PyValue, DecodeError> {
    let chars: Vec<char> = text.chars().collect();
    let p = Parser { s: &chars };
    if chars.first() == Some(&'\u{feff}') {
        return Err(p.err("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0).into());
    }
    let start = p.ws(0);
    let (value, end) = p.parse(start)?;
    let end = p.ws(end);
    if end != chars.len() {
        return Err(p.err("Extra data", end).into());
    }
    Ok(value)
}

struct Parser<'a> {
    s: &'a [char],
}

type Scan = Result<(PyValue, usize), DecodeError>;

impl Parser<'_> {
    fn at(&self, i: usize) -> Option<char> {
        self.s.get(i).copied()
    }

    fn err(&self, msg: &'static str, pos: usize) -> JsonDecodeError {
        let before = self.s.get(..pos).unwrap_or(self.s);
        let lineno = before.iter().filter(|&&c| c == '\n').count().saturating_add(1);
        let colno = match before.iter().rposition(|&c| c == '\n') {
            Some(nl) => pos.saturating_sub(nl),
            None => pos.saturating_add(1),
        };
        JsonDecodeError { msg, pos, lineno, colno }
    }

    fn ws(&self, mut i: usize) -> usize {
        while matches!(self.at(i), Some(' ' | '\t' | '\n' | '\r')) {
            i = i.saturating_add(1);
        }
        i
    }

    fn starts_with(&self, i: usize, lit: &str) -> bool {
        let mut j = i;
        for c in lit.chars() {
            if self.at(j) != Some(c) {
                return false;
            }
            j = j.saturating_add(1);
        }
        true
    }

    /// `scan_once` for a scalar (anything but `{`/`[`) at exactly `i`.
    fn scalar(&self, i: usize) -> Scan {
        let expecting = || -> DecodeError { self.err("Expecting value", i).into() };
        let Some(c) = self.at(i) else { return Err(expecting()) };
        match c {
            '"' => self.string(i.saturating_add(1)).map(|(s, e)| (PyValue::Str(s), e)),
            'n' if self.starts_with(i, "null") => Ok((PyValue::None, i.saturating_add(4))),
            't' if self.starts_with(i, "true") => Ok((PyValue::Bool(true), i.saturating_add(4))),
            'f' if self.starts_with(i, "false") => Ok((PyValue::Bool(false), i.saturating_add(5))),
            'N' if self.starts_with(i, "NaN") => Ok((PyValue::Float(f64::NAN), i.saturating_add(3))),
            'I' if self.starts_with(i, "Infinity") => Ok((PyValue::Float(f64::INFINITY), i.saturating_add(8))),
            '-' if self.starts_with(i, "-Infinity") => Ok((PyValue::Float(f64::NEG_INFINITY), i.saturating_add(9))),
            '-' | '0'..='9' => self.number(i).ok_or_else(expecting),
            _ => Err(expecting()),
        }
    }

    /// An object key and its `:` at `i`; returns the key and the start of the value.
    fn key(&self, i: usize) -> Result<(String, usize), DecodeError> {
        if self.at(i) != Some('"') {
            return Err(self.err("Expecting property name enclosed in double quotes", i).into());
        }
        let (key, after) = self.string(i.saturating_add(1))?;
        let j = self.ws(after);
        if self.at(j) != Some(':') {
            return Err(self.err("Expecting ':' delimiter", j).into());
        }
        Ok((key, self.ws(j.saturating_add(1))))
    }

    /// `scan_once` at `i`, iterative so nesting cannot overflow the stack; the C
    /// scanner's `RecursionError` is reproduced at `MAX_DEPTH`.
    fn parse(&self, start: usize) -> Scan {
        enum Frame {
            Array(Vec<PyValue>),
            Object(PyDict, String),
        }
        let mut stack: Vec<Frame> = Vec::new();
        let mut i = start;
        'value: loop {
            let (mut value, mut end) = match self.at(i) {
                Some(open @ ('{' | '[')) => {
                    let kind = if open == '{' { "object" } else { "array" };
                    if stack.len() >= MAX_DEPTH {
                        return Err(DecodeError::Recursion(kind));
                    }
                    let j = self.ws(i.saturating_add(1));
                    match (open, self.at(j)) {
                        ('{', Some('}')) => (PyValue::Dict(PyDict::new()), j.saturating_add(1)),
                        ('[', Some(']')) => (PyValue::List(Vec::new()), j.saturating_add(1)),
                        ('{', _) => {
                            let (key, next) = self.key(j)?;
                            stack.push(Frame::Object(PyDict::new(), key));
                            i = next;
                            continue 'value;
                        }
                        _ => {
                            stack.push(Frame::Array(Vec::new()));
                            i = j;
                            continue 'value;
                        }
                    }
                }
                _ => self.scalar(i)?,
            };
            loop {
                let j = self.ws(end);
                match stack.last_mut() {
                    None => return Ok((value, end)),
                    Some(Frame::Array(items)) => {
                        items.push(value);
                        match self.at(j) {
                            Some(']') => {}
                            Some(',') => {
                                i = self.ws(j.saturating_add(1));
                                continue 'value;
                            }
                            _ => return Err(self.err("Expecting ',' delimiter", j).into()),
                        }
                    }
                    Some(Frame::Object(map, key)) => {
                        map.insert(PyKey::str(std::mem::take(key)), value);
                        match self.at(j) {
                            Some('}') => {}
                            Some(',') => {
                                let (next_key, next) = self.key(self.ws(j.saturating_add(1)))?;
                                *key = next_key;
                                i = next;
                                continue 'value;
                            }
                            _ => return Err(self.err("Expecting ',' delimiter", j).into()),
                        }
                    }
                }
                // The frame just matched above is still on the stack.
                let Some(frame) = stack.pop() else {
                    return Err(self.err("Expecting value", j).into());
                };
                value = match frame {
                    Frame::Array(items) => PyValue::List(items),
                    Frame::Object(map, _) => PyValue::Dict(map),
                };
                end = j.saturating_add(1);
            }
        }
    }

    fn digits(&self, mut i: usize) -> usize {
        while matches!(self.at(i), Some('0'..='9')) {
            i = i.saturating_add(1);
        }
        i
    }

    /// `_match_number_unicode`: `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`.
    fn number(&self, start: usize) -> Option<(PyValue, usize)> {
        let mut i = start;
        if self.at(i) == Some('-') {
            i = i.saturating_add(1);
        }
        match self.at(i) {
            Some('0') => i = i.saturating_add(1),
            Some('1'..='9') => i = self.digits(i),
            _ => return None,
        }
        let int_end = i;
        let mut is_float = false;
        if self.at(i) == Some('.') && matches!(self.at(i.saturating_add(1)), Some('0'..='9')) {
            i = self.digits(i.saturating_add(1));
            is_float = true;
        }
        if matches!(self.at(i), Some('e' | 'E')) {
            let mut j = i.saturating_add(1);
            if matches!(self.at(j), Some('+' | '-')) {
                j = j.saturating_add(1);
            }
            if matches!(self.at(j), Some('0'..='9')) {
                i = self.digits(j);
                is_float = true;
            }
        }
        let text: String = self.s.get(start..i)?.iter().collect();
        if is_float {
            return text.parse::<f64>().ok().map(|f| (PyValue::Float(f), i));
        }
        let _ = int_end;
        Some((
            match text.parse::<i64>() {
                Ok(n) => PyValue::Int(n),
                Err(_) => PyValue::BigInt(text),
            },
            i,
        ))
    }

    /// `scanstring_unicode(strict=True)`; `start` is just past the opening quote.
    fn string(&self, start: usize) -> Result<(String, usize), DecodeError> {
        let begin = start.saturating_sub(1);
        let unterminated = || -> DecodeError { self.err("Unterminated string starting at", begin).into() };
        let mut out = String::new();
        let mut i = start;
        loop {
            let Some(c) = self.at(i) else { return Err(unterminated()) };
            match c {
                '"' => return Ok((out, i.saturating_add(1))),
                '\\' => {}
                c if u32::from(c) <= 0x1f => return Err(self.err("Invalid control character at", i).into()),
                c => {
                    out.push(c);
                    i = i.saturating_add(1);
                    continue;
                }
            }
            let esc_at = i.saturating_add(1);
            let Some(e) = self.at(esc_at) else { return Err(unterminated()) };
            if e != 'u' {
                let decoded = match e {
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    _ => return Err(self.err("Invalid \\escape", i).into()),
                };
                out.push(decoded);
                i = esc_at.saturating_add(1);
                continue;
            }
            let (unit, next) = self.hex4(esc_at.saturating_add(1))?;
            let mut cp = u32::from(unit);
            let mut after = next;
            if (0xd800..=0xdbff).contains(&unit) && self.at(next) == Some('\\') && self.at(next.saturating_add(1)) == Some('u') {
                let (low, next2) = self.hex4(next.saturating_add(2))?;
                if (0xdc00..=0xdfff).contains(&low) {
                    cp = 0x10000_u32
                        .saturating_add((u32::from(unit).saturating_sub(0xd800)) << 10)
                        .saturating_add(u32::from(low).saturating_sub(0xdc00));
                    after = next2;
                }
            }
            out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
            i = after;
        }
    }

    /// Four hex digits starting at `start` (just past `\u`).
    fn hex4(&self, start: usize) -> Result<(u16, usize), DecodeError> {
        let end = start.saturating_add(4);
        if end >= self.s.len() {
            return Err(self.err("Invalid \\uXXXX escape", start.saturating_sub(1)).into());
        }
        let mut v: u16 = 0;
        for j in start..end {
            let d = self.at(j).and_then(|c| c.to_digit(16)).and_then(|d| u16::try_from(d).ok());
            let Some(d) = d else {
                return Err(self.err("Invalid \\uXXXX escape", start.saturating_sub(1)).into());
            };
            v = v.wrapping_shl(4) | d;
        }
        Ok((v, end))
    }
}

// ---------------------------------------------------------------------------------------
// Python exceptions and `json.dump`'s chunked output (consolidation pass 2: moved from
// `cpact_schema::pycompat`, `cpact_results` and `cpact_utils`).
// ---------------------------------------------------------------------------------------

impl crate::py_exception::ToPyException for EncodeError {
    /// `TypeError` / `ValueError` / `RecursionError` with `str(e)`.
    fn to_py_exception(&self) -> crate::py_exception::PyException {
        let class = match self {
            Self::Type(_) => "TypeError",
            Self::Value(_) => "ValueError",
            Self::Recursion => "RecursionError",
        };
        crate::py_exception::PyException::builtin(class, self.to_string())
    }
}

impl crate::py_exception::ToPyException for DecodeError {
    /// `json.decoder.JSONDecodeError` / `RecursionError` with `str(e)`.
    fn to_py_exception(&self) -> crate::py_exception::PyException {
        match self {
            Self::Json(e) => crate::py_exception::PyException::new("json.decoder", "JSONDecodeError", e.to_string()),
            Self::Recursion(_) => crate::py_exception::PyException::builtin("RecursionError", self.to_string()),
        }
    }
}

/// The encoded form of a dict key (`"key"`), converted as `json` converts keys.
fn encoded_key(k: &PyKey) -> Result<String, EncodeError> {
    let mut one = PyDict::new();
    one.insert(k.clone(), PyValue::None);
    let text = dumps(&PyValue::Dict(one), &DumpOptions::default())?;
    Ok(text.strip_prefix('{').and_then(|t| t.strip_suffix(": null}")).unwrap_or(&text).to_owned())
}

/// `json.encoder._make_iterencode` with `indent`: the chunks in Python's order, appended
/// to `out` until the encoder raises.
fn iterencode_indent(v: &PyValue, level: usize, indent: &str, out: &mut String) -> Result<(), EncodeError> {
    match v {
        PyValue::Dict(d) if !d.is_empty() => {
            let inner = level.saturating_add(1);
            let newline_indent = format!("\n{}", indent.repeat(inner));
            out.push('{');
            out.push_str(&newline_indent);
            for (i, (k, value)) in d.iter().enumerate() {
                // The key is converted before the item separator is yielded.
                let key = encoded_key(k)?;
                if i > 0 {
                    out.push(',');
                    out.push_str(&newline_indent);
                }
                out.push_str(&key);
                out.push_str(": ");
                iterencode_indent(value, inner, indent, out)?;
            }
            out.push('\n');
            out.push_str(&indent.repeat(level));
            out.push('}');
        }
        PyValue::List(items) | PyValue::Tuple(items) if !items.is_empty() => {
            let inner = level.saturating_add(1);
            let newline_indent = format!("\n{}", indent.repeat(inner));
            for (i, item) in items.iter().enumerate() {
                out.push_str(if i == 0 { "[" } else { "," });
                out.push_str(&newline_indent);
                iterencode_indent(item, inner, indent, out)?;
            }
            out.push('\n');
            out.push_str(&indent.repeat(level));
            out.push(']');
        }
        // CATCH-ALL: empty containers and scalars are one chunk (or raise TypeError).
        other => out.push_str(&dumps(other, &DumpOptions::default())?),
    }
    Ok(())
}

/// `json.dump(value, fp, indent=indent)` (every other argument defaulted): the text
/// written to `fp` and the error the encoder raised part-way (`json.dump` writes chunk
/// by chunk, so the chunks before the failure stay in the file). Nesting depth is
/// bounded by the loaders (≤ ~250 levels for CPACT's inputs), far below the pure-Python
/// encoder's recursion limit, which is not modelled.
#[must_use]
pub fn dump_indent_partial(value: &PyValue, indent: usize) -> (String, Option<EncodeError>) {
    let mut out = String::new();
    let err = iterencode_indent(value, 0, &" ".repeat(indent), &mut out).err();
    (out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_json_dump() {
        let mut d = PyDict::new();
        d.insert(PyKey::str("a"), PyValue::List(vec![PyValue::Int(1), PyValue::Str("x".into())]));
        d.insert(PyKey::str("b"), PyValue::Dict(PyDict::new()));
        let (text, err) = dump_indent_partial(&PyValue::Dict(d.clone()), 4);
        assert!(err.is_none());
        assert_eq!(Ok(text), dumps(&PyValue::Dict(d.clone()), &DumpOptions::indent(4)));
        let date = PyValue::Date(crate::PyDate { year: 2024, month: 1, day: 2 });
        d.insert(PyKey::str("c"), PyValue::List(vec![date]));
        let (text, err) = dump_indent_partial(&PyValue::Dict(d.clone()), 4);
        assert_eq!(text, "{\n    \"a\": [\n        1,\n        \"x\"\n    ],\n    \"b\": {},\n    \"c\": [\n        ");
        assert_eq!(err.map(|e| e.to_string()), Some("Object of type date is not JSON serializable".to_owned()));
        let mut k = PyDict::new();
        k.insert(PyKey::str("a"), PyValue::Int(1));
        k.insert(PyKey(PyValue::Tuple(vec![PyValue::Int(1)])), PyValue::Int(2));
        let (text, err) = dump_indent_partial(&PyValue::Dict(k), 4);
        assert_eq!(text, "{\n    \"a\": 1");
        assert_eq!(err.map(|e| e.to_string()), Some("keys must be str, int, float, bool or None, not tuple".to_owned()));
    }

    fn d(pairs: Vec<(&str, PyValue)>) -> PyValue {
        PyValue::Dict(pairs.into_iter().map(|(k, v)| (PyKey::str(k), v)).collect())
    }

    // Expected strings are CPython 3.11 output.
    #[test]
    fn dumps_matches_python() {
        let v = d(vec![
            (
                "a",
                PyValue::List(vec![
                    PyValue::Int(1),
                    PyValue::Float(2.5),
                    PyValue::Float(f64::NAN),
                    PyValue::None,
                    PyValue::Bool(true),
                    PyValue::Str("\u{e9}\x7f\u{1f4c1}".into()),
                ]),
            ),
            ("b", d(vec![])),
        ]);
        assert_eq!(
            dumps(&v, &DumpOptions::indent(4)).unwrap(),
            "{\n    \"a\": [\n        1,\n        2.5,\n        NaN,\n        null,\n        true,\n        \"\\u00e9\\u007f\\ud83d\\udcc1\"\n    ],\n    \"b\": {}\n}"
        );
        assert_eq!(dumps(&v, &DumpOptions::default()).unwrap(), "{\"a\": [1, 2.5, NaN, null, true, \"\\u00e9\\u007f\\ud83d\\udcc1\"], \"b\": {}}");
        let raw = DumpOptions { ensure_ascii: false, ..DumpOptions::default() };
        assert_eq!(dumps(&PyValue::Str("\u{e9}\x7f\x01\t".into()), &raw).unwrap(), "\"\u{e9}\x7f\\u0001\\t\"");
        let mut keys = PyDict::new();
        keys.insert(PyKey(PyValue::Int(1)), PyValue::Int(2));
        keys.insert(PyKey(PyValue::None), PyValue::Int(3));
        keys.insert(PyKey(PyValue::Float(1.5)), PyValue::Int(4));
        keys.insert(PyKey(PyValue::Bool(true)), PyValue::Int(5));
        assert_eq!(dumps(&PyValue::Dict(keys), &DumpOptions::default()).unwrap(), "{\"1\": 5, \"null\": 3, \"1.5\": 4}");
        assert_eq!(dumps(&PyValue::List(vec![]), &DumpOptions::indent(2)).unwrap(), "[]");
        assert_eq!(dumps(&PyValue::Float(1e16), &DumpOptions::default()).unwrap(), "1e+16");
    }

    #[test]
    fn dumps_errors_match_python() {
        let date = PyValue::Date(crate::value::PyDate { year: 2024, month: 1, day: 1 });
        assert_eq!(dumps(&date, &DumpOptions::default()).unwrap_err().to_string(), "Object of type date is not JSON serializable");
        let sorted = DumpOptions { sort_keys: true, ..DumpOptions::default() };
        let mut mixed = PyDict::new();
        mixed.insert(PyKey::str("b"), PyValue::None);
        mixed.insert(PyKey(PyValue::Int(1)), PyValue::None);
        assert_eq!(
            dumps(&PyValue::Dict(mixed), &sorted).unwrap_err().to_string(),
            "'<' not supported between instances of 'int' and 'str'"
        );
        let mut ok = PyDict::new();
        ok.insert(PyKey::str("b"), PyValue::Int(1));
        ok.insert(PyKey::str("a"), PyValue::Int(2));
        assert_eq!(dumps(&PyValue::Dict(ok), &sorted).unwrap(), "{\"a\": 2, \"b\": 1}");
        let strict = DumpOptions { allow_nan: false, ..DumpOptions::default() };
        assert_eq!(
            dumps(&PyValue::Float(f64::INFINITY), &strict).unwrap_err().to_string(),
            "Out of range float values are not JSON compliant"
        );
    }

    #[test]
    fn loads_values_match_python() {
        let v = loads(" {\"a\": [1, -0, 2.5e3, -1E-2, 12345678901234567890, NaN, -Infinity], \"a\": \"\\ud83d\\udcc1\\u00e9\\/\", \"b\": null} ").unwrap();
        assert_eq!(
            crate::py_fmt::repr(&v),
            "{'a': '\u{1f4c1}\u{e9}/', 'b': None}"
        );
        let arr = loads("[1, -0, 2.5e3, -1E-2, 12345678901234567890, 1e400]").unwrap();
        assert_eq!(crate::py_fmt::repr(&arr), "[1, 0, 2500.0, -0.01, 12345678901234567890, inf]");
    }

    #[test]
    fn loads_errors_match_python() {
        let cases: &[(&str, &str)] = &[
            ("", "Expecting value: line 1 column 1 (char 0)"),
            ("\n\n  x", "Expecting value: line 3 column 3 (char 4)"),
            ("{\"a\" 1}", "Expecting ':' delimiter: line 1 column 6 (char 5)"),
            ("{\"a\": 1,}", "Expecting property name enclosed in double quotes: line 1 column 9 (char 8)"),
            ("{'a': 1}", "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"),
            ("[1, 2", "Expecting ',' delimiter: line 1 column 6 (char 5)"),
            ("[1,]", "Expecting value: line 1 column 4 (char 3)"),
            ("{\"a\": 1} x", "Extra data: line 1 column 10 (char 9)"),
            ("\"abc", "Unterminated string starting at: line 1 column 1 (char 0)"),
            ("\"a\tb\"", "Invalid control character at: line 1 column 3 (char 2)"),
            ("\"a\\qb\"", "Invalid \\escape: line 1 column 3 (char 2)"),
            ("\"\\u12x4\"", "Invalid \\uXXXX escape: line 1 column 3 (char 2)"),
            ("\"\\u12", "Invalid \\uXXXX escape: line 1 column 3 (char 2)"),
            ("\u{feff}{}", "Unexpected UTF-8 BOM (decode using utf-8-sig): line 1 column 1 (char 0)"),
            ("[\u{e9}]", "Expecting value: line 1 column 2 (char 1)"),
            ("{\"\u{e9}\": tru}", "Expecting value: line 1 column 7 (char 6)"),
            ("01", "Extra data: line 1 column 2 (char 1)"),
            ("-", "Expecting value: line 1 column 1 (char 0)"),
        ];
        for (text, want) in cases {
            assert_eq!(loads(text).unwrap_err().to_string(), *want, "loads({text:?})");
        }
    }

    /// Deep nesting must give Python's `RecursionError` and must never overflow the
    /// stack the program runs on ([`crate::MIN_STACK_BYTES`]).
    #[test]
    fn deep_nesting_is_bounded_without_stack_overflow() {
        let worker = std::thread::Builder::new().stack_size(crate::MIN_STACK_BYTES).spawn(|| {
            assert!(matches!(loads(&"[".repeat(5000)), Err(DecodeError::Recursion("array"))));
            assert!(matches!(loads(&"{\"a\": ".repeat(5000)), Err(DecodeError::Recursion("object"))));
            let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
            let v = loads(&ok).unwrap();
            assert_eq!(dumps(&v, &DumpOptions::indent(1)).unwrap().matches('[').count(), MAX_DEPTH);
            let mut nested = PyValue::Int(0);
            for _ in 0..=MAX_DEPTH {
                nested = PyValue::List(vec![nested]);
            }
            assert_eq!(dumps(&nested, &DumpOptions::default()), Err(EncodeError::Recursion));
        });
        worker.unwrap().join().unwrap();
    }
}
