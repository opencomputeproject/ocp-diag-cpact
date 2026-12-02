// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Tokenizer. Python reference: `yaml/scanner.py` (PyYAML 6.0.3) and
//! `ruamel/yaml/scanner.py` (`Scanner` + `RoundTripScanner`, 0.19.1). One port with
//! the ruamel deltas behind `Flavor::Ruamel`; method names follow Python.

use super::Flavor;
use super::error::{Mark, R, Raw, YamlErrorKind};
use super::read::Reader;
use crate::py_fmt::str_repr;
use indexmap::IndexMap;
use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirValue {
    None,
    Yaml(u64, u64),
    Tag(String, String),
}

#[derive(Debug, Clone)]
pub(crate) enum Tok {
    StreamStart,
    StreamEnd,
    Directive { name: String, value: DirValue },
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias(String),
    Anchor(String),
    Tag(Option<String>, String),
    Scalar { value: String, plain: bool, style: Option<char> },
    Comment,
}

/// Token class (for `check_token(*choices)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TK {
    StreamStart,
    StreamEnd,
    Directive,
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowMappingStart,
    FlowSequenceEnd,
    FlowMappingEnd,
    Key,
    Value,
    BlockEntry,
    FlowEntry,
    Alias,
    Anchor,
    Tag,
    Scalar,
    Comment,
}

impl TK {
    /// `Token.id`. Python reference: yaml/tokens.py.
    pub fn id(self) -> &'static str {
        match self {
            Self::StreamStart => "<stream start>",
            Self::StreamEnd => "<stream end>",
            Self::Directive => "<directive>",
            Self::DocumentStart => "<document start>",
            Self::DocumentEnd => "<document end>",
            Self::BlockSequenceStart => "<block sequence start>",
            Self::BlockMappingStart => "<block mapping start>",
            Self::BlockEnd => "<block end>",
            Self::FlowSequenceStart => "[",
            Self::FlowMappingStart => "{",
            Self::FlowSequenceEnd => "]",
            Self::FlowMappingEnd => "}",
            Self::Key => "?",
            Self::Value => ":",
            Self::BlockEntry => "-",
            Self::FlowEntry => ",",
            Self::Alias => "<alias>",
            Self::Anchor => "<anchor>",
            Self::Tag => "<tag>",
            Self::Scalar => "<scalar>",
            Self::Comment => "<comment>",
        }
    }
}

impl Tok {
    pub fn kind(&self) -> TK {
        match self {
            Self::StreamStart => TK::StreamStart,
            Self::StreamEnd => TK::StreamEnd,
            Self::Directive { .. } => TK::Directive,
            Self::DocumentStart => TK::DocumentStart,
            Self::DocumentEnd => TK::DocumentEnd,
            Self::BlockSequenceStart => TK::BlockSequenceStart,
            Self::BlockMappingStart => TK::BlockMappingStart,
            Self::BlockEnd => TK::BlockEnd,
            Self::FlowSequenceStart => TK::FlowSequenceStart,
            Self::FlowMappingStart => TK::FlowMappingStart,
            Self::FlowSequenceEnd => TK::FlowSequenceEnd,
            Self::FlowMappingEnd => TK::FlowMappingEnd,
            Self::Key => TK::Key,
            Self::Value => TK::Value,
            Self::BlockEntry => TK::BlockEntry,
            Self::FlowEntry => TK::FlowEntry,
            Self::Alias(_) => TK::Alias,
            Self::Anchor(_) => TK::Anchor,
            Self::Tag(..) => TK::Tag,
            Self::Scalar { .. } => TK::Scalar,
            Self::Comment => TK::Comment,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub tok: Tok,
    pub start: Mark,
    pub end: Mark,
}

#[derive(Debug, Clone, Copy)]
struct SimpleKey {
    token_number: usize,
    required: bool,
    index: usize,
    line: usize,
    column: usize,
    mark: Mark,
}

fn is_end(c: char) -> bool {
    matches!(c, '\0' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}
/// `'\0 \t\r\n\x85\u2028\u2029'` (ruamel `_THE_END_SPACE_TAB`).
fn is_end_st(c: char) -> bool {
    c == ' ' || c == '\t' || is_end(c)
}
/// `'\0 \r\n\x85\u2028\u2029'`.
fn is_end_s(c: char) -> bool {
    c == ' ' || is_end(c)
}
fn is_break(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}
fn is_alnum_dash(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}
fn is_hex(c: char) -> bool {
    c.is_ascii_hexdigit()
}
fn rc(c: char) -> String {
    str_repr(&c.to_string())
}
fn ci(x: usize) -> i64 {
    i64::try_from(x).unwrap_or(i64::MAX)
}

/// ruamel `check_anchorname_char` (compat.py).
fn check_anchorname_char(c: char) -> bool {
    if ",[]{}".contains(c) {
        return false;
    }
    matches!(c, '\u{21}'..='\u{7e}' | '\u{a0}'..='\u{d7ff}' | '\u{10000}'..='\u{10ffff}')
        || (('\u{e000}'..='\u{fffd}').contains(&c) && c != '\u{feff}')
}

const ESCAPE_REPLACEMENTS: [(char, char); 18] = [
    ('0', '\0'),
    ('a', '\u{7}'),
    ('b', '\u{8}'),
    ('t', '\t'),
    ('\t', '\t'),
    ('n', '\n'),
    ('v', '\u{b}'),
    ('f', '\u{c}'),
    ('r', '\r'),
    ('e', '\u{1b}'),
    (' ', ' '),
    ('"', '"'),
    ('\\', '\\'),
    ('/', '/'),
    ('N', '\u{85}'),
    ('_', '\u{a0}'),
    ('L', '\u{2028}'),
    ('P', '\u{2029}'),
];

fn serr(context: Option<&str>, cmark: Option<Mark>, problem: impl Into<String>, pmark: Mark) -> Raw {
    Raw::marked(YamlErrorKind::ScannerError, context, cmark, problem, Some(pmark))
}

/// `str(UnicodeDecodeError)` for `bytes(codes).decode('utf-8')`, or `None` if valid.
/// Mirrors CPython's UTF-8 decoder error ranges and reasons.
pub(crate) fn utf8_decode_error(bytes: &[u8]) -> Option<String> {
    let n = bytes.len();
    let mut i = 0usize;
    let cont = |b: Option<&u8>, lo: u8, hi: u8| b.is_some_and(|b| (lo..=hi).contains(b));
    while i < n {
        let b0 = bytes.get(i).copied().unwrap_or(0);
        let (need, lo1, hi1) = match b0 {
            0x00..=0x7f => {
                i = i.saturating_add(1);
                continue;
            }
            0xc2..=0xdf => (1usize, 0x80u8, 0xbfu8),
            0xe0 => (2, 0xa0, 0xbf),
            0xed => (2, 0x80, 0x9f),
            0xe1..=0xef => (2, 0x80, 0xbf),
            0xf0 => (3, 0x90, 0xbf),
            0xf4 => (3, 0x80, 0x8f),
            0xf1..=0xf3 => (3, 0x80, 0xbf),
            _ => return Some(fmt_decode_err(bytes, i, i.saturating_add(1), "invalid start byte")),
        };
        for k in 1..=need {
            let at = i.saturating_add(k);
            let (lo, hi) = if k == 1 { (lo1, hi1) } else { (0x80, 0xbf) };
            match bytes.get(at) {
                None => return Some(fmt_decode_err(bytes, i, n, "unexpected end of data")),
                b if !cont(b, lo, hi) => return Some(fmt_decode_err(bytes, i, at, "invalid continuation byte")),
                _ => {}
            }
        }
        i = i.saturating_add(need).saturating_add(1);
    }
    None
}

fn fmt_decode_err(bytes: &[u8], start: usize, end: usize, reason: &str) -> String {
    if end.saturating_sub(start) <= 1 {
        let b = bytes.get(start).copied().unwrap_or(0);
        format!("'utf-8' codec can't decode byte 0x{b:02x} in position {start}: {reason}")
    } else {
        format!("'utf-8' codec can't decode bytes in position {start}-{}: {reason}", end.saturating_sub(1))
    }
}

pub(crate) struct Scanner {
    pub r: Reader,
    flavor: Flavor,
    pub done: bool,
    /// PyYAML `flow_level` (may go negative on a stray `]`/`}`).
    flow_level_py: i64,
    /// ruamel `flow_context`.
    flow_context: Vec<char>,
    pub tokens: VecDeque<Token>,
    pub tokens_taken: usize,
    indent: i64,
    indents: Vec<i64>,
    allow_simple_key: bool,
    possible_simple_keys: IndexMap<i64, SimpleKey>,
    /// ruamel `Scanner.yaml_version` (set by a `%YAML` directive).
    pub yaml_version: Option<(u64, u64)>,
}

/// ruamel default processing version (`compat._DEFAULT_YAML_VERSION`).
pub(crate) const DEFAULT_VERSION: (u64, u64) = (1, 2);

impl Scanner {
    pub fn new(r: Reader, flavor: Flavor) -> Self {
        let mark = r.mark();
        let mut tokens = VecDeque::new();
        tokens.push_back(Token { tok: Tok::StreamStart, start: mark, end: mark });
        Self {
            r,
            flavor,
            done: false,
            flow_level_py: 0,
            flow_context: Vec::new(),
            tokens,
            tokens_taken: 0,
            indent: -1,
            indents: Vec::new(),
            allow_simple_key: true,
            possible_simple_keys: IndexMap::new(),
            yaml_version: None,
        }
    }

    fn rt(&self) -> bool {
        self.flavor == Flavor::Ruamel
    }

    /// ruamel `scanner_processing_version` (resolver.processing_version).
    pub fn pv(&self) -> (u64, u64) {
        self.yaml_version.unwrap_or(DEFAULT_VERSION)
    }

    fn flow_level(&self) -> i64 {
        match self.flavor {
            Flavor::PyYaml => self.flow_level_py,
            Flavor::Ruamel => ci(self.flow_context.len()),
        }
    }

    fn in_flow(&self) -> bool {
        self.flow_level() != 0
    }

    fn peek(&mut self, i: usize) -> R<char> {
        self.r.peek(i)
    }
    fn fwd(&mut self, n: usize) -> R<()> {
        self.r.forward(n)
    }
    fn mark(&self) -> Mark {
        self.r.mark()
    }
    fn col(&self) -> i64 {
        ci(self.r.column)
    }

    // ---- public API (Python: check_token / peek_token / get_token) ----

    pub fn check_token(&mut self, choices: &[TK]) -> R<bool> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        if self.rt() {
            self.gather_comments()?;
        }
        Ok(self.tokens.front().is_some_and(|t| choices.contains(&t.tok.kind())))
    }

    pub fn peek_token(&mut self) -> R<Option<&Token>> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        if self.rt() {
            self.gather_comments()?;
        }
        Ok(self.tokens.front())
    }

    pub fn get_token(&mut self) -> R<Option<Token>> {
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
        }
        if self.rt() {
            self.gather_comments()?;
            self.rt_post_comments()?;
        }
        if self.tokens.is_empty() {
            return Ok(None);
        }
        self.tokens_taken = self.tokens_taken.saturating_add(1);
        Ok(self.tokens.pop_front())
    }

    fn kind_at(&self, i: usize) -> Option<TK> {
        self.tokens.get(i).map(|t| t.tok.kind())
    }

    /// RoundTripScanner._gather_comments (comment attachment itself is not modelled).
    fn gather_comments(&mut self) -> R<()> {
        if self.tokens.is_empty() {
            return Ok(());
        }
        if self.kind_at(0) == Some(TK::Comment) {
            self.tokens.pop_front();
            self.tokens_taken = self.tokens_taken.saturating_add(1);
        }
        while self.need_more_tokens()? {
            self.fetch_more_tokens()?;
            if self.tokens.is_empty() {
                return Ok(());
            }
            if self.kind_at(0) == Some(TK::Comment) {
                self.tokens_taken = self.tokens_taken.saturating_add(1);
                self.tokens.pop_front();
            }
        }
        if !self.done && self.tokens.len() < 2 {
            self.fetch_more_tokens()?;
        }
        Ok(())
    }

    /// The post-comment pulling part of RoundTripScanner.get_token.
    fn rt_post_comments(&mut self) -> R<()> {
        if self.tokens.len() < 2 || self.kind_at(1) != Some(TK::Comment) {
            return Ok(());
        }
        let (k0, end0) = match self.tokens.front() {
            Some(t) => (t.tok.kind(), t.end.line),
            None => return Ok(()),
        };
        let c_line = self.tokens.get(1).map_or(0, |t| t.start.line);
        let first = matches!(k0, TK::Scalar | TK::Value | TK::FlowSequenceEnd | TK::FlowMappingEnd) && end0 == c_line;
        let second = k0 == TK::Scalar && end0 != c_line;
        if first || second {
            self.tokens_taken = self.tokens_taken.saturating_add(1);
            self.tokens.remove(1);
            self.fetch_more_tokens()?;
            while self.tokens.len() > 1 && self.kind_at(1) == Some(TK::Comment) {
                self.tokens_taken = self.tokens_taken.saturating_add(1);
                self.tokens.remove(1);
                self.fetch_more_tokens()?;
            }
        }
        Ok(())
    }

    fn need_more_tokens(&mut self) -> R<bool> {
        if self.done {
            return Ok(false);
        }
        if self.tokens.is_empty() {
            return Ok(true);
        }
        self.stale_possible_simple_keys()?;
        Ok(self.next_possible_simple_key() == Some(self.tokens_taken))
    }

    fn push(&mut self, tok: Tok, start: Mark, end: Mark) {
        self.tokens.push_back(Token { tok, start, end });
    }

    fn fetch_more_tokens(&mut self) -> R<()> {
        if self.rt() {
            if let Some((s, e)) = self.scan_to_next_token_rt()? {
                // fetch_comment
                self.push(Tok::Comment, s, e);
                return Ok(());
            }
        } else {
            self.scan_to_next_token()?;
        }
        self.stale_possible_simple_keys()?;
        let col = self.col();
        self.unwind_indent(col);
        let ch = self.peek(0)?;
        if ch == '\0' {
            return self.fetch_stream_end();
        }
        if ch == '%' && self.check_directive() {
            return self.fetch_directive();
        }
        if ch == '-' && self.check_document_start()? {
            return self.fetch_document_indicator(Tok::DocumentStart);
        }
        if ch == '.' && self.check_document_end()? {
            return self.fetch_document_indicator(Tok::DocumentEnd);
        }
        match ch {
            '[' => return self.fetch_flow_collection_start(Tok::FlowSequenceStart, '['),
            '{' => return self.fetch_flow_collection_start(Tok::FlowMappingStart, '{'),
            ']' => return self.fetch_flow_collection_end(Tok::FlowSequenceEnd),
            '}' => return self.fetch_flow_collection_end(Tok::FlowMappingEnd),
            ',' => return self.fetch_flow_entry(),
            _ => {} // CATCH-ALL: the remaining checks below, in Python's order
        }
        if ch == '-' && self.check_block_entry()? {
            return self.fetch_block_entry();
        }
        if ch == '?' && self.check_key()? {
            return self.fetch_key();
        }
        if ch == ':' && self.check_value()? {
            return self.fetch_value();
        }
        if ch == '*' {
            return self.fetch_anchor_or_alias(true);
        }
        if ch == '&' {
            return self.fetch_anchor_or_alias(false);
        }
        if ch == '!' {
            self.save_possible_simple_key()?;
            self.allow_simple_key = false;
            let t = self.scan_tag()?;
            self.tokens.push_back(t);
            return Ok(());
        }
        if (ch == '|' || ch == '>') && !self.in_flow() {
            self.allow_simple_key = true;
            self.remove_possible_simple_key()?;
            let t = self.scan_block_scalar(ch)?;
            self.tokens.push_back(t);
            return Ok(());
        }
        if ch == '\'' || ch == '"' {
            self.save_possible_simple_key()?;
            self.allow_simple_key = false;
            let t = self.scan_flow_scalar(ch)?;
            self.tokens.push_back(t);
            return Ok(());
        }
        if self.check_plain()? {
            self.save_possible_simple_key()?;
            self.allow_simple_key = false;
            let t = self.scan_plain()?;
            self.tokens.push_back(t);
            return Ok(());
        }
        Err(serr(
            Some("while scanning for the next token"),
            None,
            format!("found character {} that cannot start any token", rc(ch)),
            self.mark(),
        ))
    }

    // ---- simple keys ----

    fn next_possible_simple_key(&self) -> Option<usize> {
        self.possible_simple_keys.values().map(|k| k.token_number).min()
    }

    fn stale_possible_simple_keys(&mut self) -> R<()> {
        let levels: Vec<i64> = self.possible_simple_keys.keys().copied().collect();
        for level in levels {
            let Some(key) = self.possible_simple_keys.get(&level).copied() else { continue };
            if key.line != self.r.line || self.r.index.saturating_sub(key.index) > 1024 {
                if key.required {
                    return Err(serr(
                        Some("while scanning a simple key"),
                        Some(key.mark),
                        "could not find expected ':'",
                        self.mark(),
                    ));
                }
                self.possible_simple_keys.shift_remove(&level);
            }
        }
        Ok(())
    }

    fn save_possible_simple_key(&mut self) -> R<()> {
        let required = !self.in_flow() && self.indent == self.col();
        if self.allow_simple_key {
            self.remove_possible_simple_key()?;
            let token_number = self.tokens_taken.saturating_add(self.tokens.len());
            let key = SimpleKey {
                token_number,
                required,
                index: self.r.index,
                line: self.r.line,
                column: self.r.column,
                mark: self.mark(),
            };
            let fl = self.flow_level();
            self.possible_simple_keys.insert(fl, key);
        }
        Ok(())
    }

    fn remove_possible_simple_key(&mut self) -> R<()> {
        let fl = self.flow_level();
        if let Some(key) = self.possible_simple_keys.get(&fl).copied() {
            if key.required {
                return Err(serr(
                    Some("while scanning a simple key"),
                    Some(key.mark),
                    "could not find expected ':'",
                    self.mark(),
                ));
            }
            self.possible_simple_keys.shift_remove(&fl);
        }
        Ok(())
    }

    // ---- indentation ----

    fn unwind_indent(&mut self, column: i64) {
        if self.in_flow() {
            return;
        }
        while self.indent > column {
            let mark = self.mark();
            self.indent = self.indents.pop().unwrap_or(-1);
            self.push(Tok::BlockEnd, mark, mark);
        }
    }

    fn add_indent(&mut self, column: i64) -> bool {
        if self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            return true;
        }
        false
    }

    // ---- fetchers ----

    fn fetch_stream_end(&mut self) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        self.possible_simple_keys.clear();
        let mark = self.mark();
        self.push(Tok::StreamEnd, mark, mark);
        self.done = true;
        Ok(())
    }

    fn fetch_directive(&mut self) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let t = self.scan_directive()?;
        self.tokens.push_back(t);
        Ok(())
    }

    fn fetch_document_indicator(&mut self, tok: Tok) -> R<()> {
        self.unwind_indent(-1);
        self.remove_possible_simple_key()?;
        self.allow_simple_key = false;
        let start = self.mark();
        self.fwd(3)?;
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_collection_start(&mut self, tok: Tok, ch: char) -> R<()> {
        self.save_possible_simple_key()?;
        match self.flavor {
            Flavor::PyYaml => self.flow_level_py = self.flow_level_py.saturating_add(1),
            Flavor::Ruamel => self.flow_context.push(ch),
        }
        self.allow_simple_key = true;
        let start = self.mark();
        self.fwd(1)?;
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_collection_end(&mut self, tok: Tok) -> R<()> {
        self.remove_possible_simple_key()?;
        match self.flavor {
            Flavor::PyYaml => self.flow_level_py = self.flow_level_py.saturating_sub(1),
            Flavor::Ruamel => {
                self.flow_context.pop();
            }
        }
        self.allow_simple_key = false;
        let start = self.mark();
        self.fwd(1)?;
        let end = self.mark();
        self.push(tok, start, end);
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> R<()> {
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let start = self.mark();
        self.fwd(1)?;
        let end = self.mark();
        self.push(Tok::FlowEntry, start, end);
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> R<()> {
        if !self.in_flow() {
            if !self.allow_simple_key {
                return Err(serr(None, None, "sequence entries are not allowed here", self.mark()));
            }
            let col = self.col();
            if self.add_indent(col) {
                let mark = self.mark();
                self.push(Tok::BlockSequenceStart, mark, mark);
            }
        }
        self.allow_simple_key = true;
        self.remove_possible_simple_key()?;
        let start = self.mark();
        self.fwd(1)?;
        let end = self.mark();
        self.push(Tok::BlockEntry, start, end);
        Ok(())
    }

    fn fetch_key(&mut self) -> R<()> {
        if !self.in_flow() {
            if !self.allow_simple_key {
                return Err(serr(None, None, "mapping keys are not allowed here", self.mark()));
            }
            let col = self.col();
            if self.add_indent(col) {
                let mark = self.mark();
                self.push(Tok::BlockMappingStart, mark, mark);
            }
        }
        self.allow_simple_key = !self.in_flow();
        self.remove_possible_simple_key()?;
        let start = self.mark();
        self.fwd(1)?;
        let end = self.mark();
        self.push(Tok::Key, start, end);
        Ok(())
    }

    fn insert_token(&mut self, at: usize, tok: Tok, mark: Mark) {
        let t = Token { tok, start: mark, end: mark };
        if at <= self.tokens.len() {
            self.tokens.insert(at, t);
        } else {
            self.tokens.push_back(t);
        }
    }

    fn fetch_value(&mut self) -> R<()> {
        let fl = self.flow_level();
        if let Some(key) = self.possible_simple_keys.get(&fl).copied() {
            self.possible_simple_keys.shift_remove(&fl);
            let at = key.token_number.saturating_sub(self.tokens_taken);
            self.insert_token(at, Tok::Key, key.mark);
            if !self.in_flow() && self.add_indent(ci(key.column)) {
                self.insert_token(at, Tok::BlockMappingStart, key.mark);
            }
            self.allow_simple_key = false;
        } else {
            if !self.in_flow() && !self.allow_simple_key {
                return Err(serr(None, None, "mapping values are not allowed here", self.mark()));
            }
            if !self.in_flow() {
                let col = self.col();
                if self.add_indent(col) {
                    let mark = self.mark();
                    self.push(Tok::BlockMappingStart, mark, mark);
                }
            }
            self.allow_simple_key = !self.in_flow();
            self.remove_possible_simple_key()?;
        }
        let start = self.mark();
        self.fwd(1)?;
        let end = self.mark();
        self.push(Tok::Value, start, end);
        Ok(())
    }

    fn fetch_anchor_or_alias(&mut self, alias: bool) -> R<()> {
        self.save_possible_simple_key()?;
        self.allow_simple_key = false;
        let t = self.scan_anchor(alias)?;
        self.tokens.push_back(t);
        Ok(())
    }

    // ---- checkers ----

    fn check_directive(&self) -> bool {
        self.r.column == 0
    }

    fn check_document_start(&mut self) -> R<bool> {
        Ok(self.r.column == 0 && self.r.prefix(3)? == "---" && is_end_st(self.peek(3)?))
    }

    fn check_document_end(&mut self) -> R<bool> {
        Ok(self.r.column == 0 && self.r.prefix(3)? == "..." && is_end_st(self.peek(3)?))
    }

    fn check_block_entry(&mut self) -> R<bool> {
        Ok(is_end_st(self.peek(1)?))
    }

    fn check_key(&mut self) -> R<bool> {
        if self.in_flow() {
            return Ok(true);
        }
        Ok(is_end_st(self.peek(1)?))
    }

    fn check_value(&mut self) -> R<bool> {
        if self.rt() && self.pv() != (1, 1) {
            if self.in_flow() {
                if self.flow_context.last() == Some(&'[') {
                    if !is_end_st(self.peek(1)?) {
                        return Ok(false);
                    }
                } else if self.tokens.back().is_some_and(|t| t.tok.kind() == TK::Value) && !is_end_st(self.peek(1)?) {
                    return Ok(false);
                }
                return Ok(true);
            }
        } else if self.in_flow() {
            return Ok(true);
        }
        Ok(is_end_st(self.peek(1)?))
    }

    fn check_plain(&mut self) -> R<bool> {
        const SPECIAL: &str = "\0 \t\r\n\u{85}\u{2028}\u{2029}-?:,[]{}#&*!|>'\"%@`";
        let ch = self.peek(0)?;
        if self.rt() && self.pv() != (1, 1) {
            if !SPECIAL.contains(ch) {
                return Ok(true);
            }
            let ch1 = self.peek(1)?;
            if ch == '-' && !is_end_st(ch1) {
                return Ok(true);
            }
            if ch == ':' && self.in_flow() && ch1 != ' ' && ch1 != '\t' {
                return Ok(true);
            }
            return Ok(!is_end_st(ch1) && (ch == '-' || (!self.in_flow() && (ch == '?' || ch == ':'))));
        }
        if !SPECIAL.contains(ch) {
            return Ok(true);
        }
        let ch1 = self.peek(1)?;
        Ok(!is_end_st(ch1) && (ch == '-' || (!self.in_flow() && (ch == '?' || ch == ':'))))
    }

    // ---- scanners ----

    fn scan_line_break(&mut self) -> R<String> {
        let ch = self.peek(0)?;
        if matches!(ch, '\r' | '\n' | '\u{85}') {
            if self.r.prefix(2)? == "\r\n" {
                self.fwd(2)?;
            } else {
                self.fwd(1)?;
            }
            return Ok("\n".to_owned());
        }
        if matches!(ch, '\u{2028}' | '\u{2029}') {
            self.fwd(1)?;
            return Ok(ch.to_string());
        }
        Ok(String::new())
    }

    fn scan_to_next_token(&mut self) -> R<()> {
        if self.r.index == 0 && self.peek(0)? == '\u{feff}' {
            self.fwd(1)?;
        }
        loop {
            while self.peek(0)? == ' ' {
                self.fwd(1)?;
            }
            if self.peek(0)? == '#' {
                while !is_end(self.peek(0)?) {
                    self.fwd(1)?;
                }
            }
            if self.scan_line_break()?.is_empty() {
                return Ok(());
            }
            if !self.in_flow() {
                self.allow_simple_key = true;
            }
        }
    }

    /// RoundTripScanner.scan_to_next_token: returns a comment's (start, end) marks.
    fn scan_to_next_token_rt(&mut self) -> R<Option<(Mark, Mark)>> {
        if self.r.index == 0 && self.peek(0)? == '\u{feff}' {
            self.fwd(1)?;
        }
        let tabs = self.flow_level() > 0;
        loop {
            loop {
                let c = self.peek(0)?;
                if c == ' ' || (tabs && c == '\t') {
                    self.fwd(1)?;
                } else {
                    break;
                }
            }
            if self.peek(0)? == '#' {
                let start = self.mark();
                self.fwd(1)?;
                loop {
                    let ch = self.peek(0)?;
                    if ch == '\0' {
                        break;
                    }
                    self.fwd(1)?;
                    if is_end(ch) {
                        break;
                    }
                }
                while !self.scan_line_break()?.is_empty() {}
                let end = self.mark();
                if !self.in_flow() {
                    self.allow_simple_key = true;
                }
                return Ok(Some((start, end)));
            }
            if self.scan_line_break()?.is_empty() {
                return Ok(None);
            }
            if !self.in_flow() {
                self.allow_simple_key = true;
            }
            if self.peek(0)? == '\n' {
                let start = self.mark();
                loop {
                    // scan_line_break(empty_line=True)
                    let c = self.peek(0)?;
                    if is_break(c) {
                        self.scan_line_break()?;
                    } else if c == ' ' || c == '\t' {
                        self.fwd(1)?;
                    } else {
                        break;
                    }
                }
                let end = self.mark();
                return Ok(Some((start, end)));
            }
        }
    }

    fn scan_directive(&mut self) -> R<Token> {
        let start = self.mark();
        self.fwd(1)?;
        let name = self.scan_directive_name(start)?;
        let value;
        let end;
        if name == "YAML" {
            value = self.scan_yaml_directive_value(start)?;
            end = self.mark();
        } else if name == "TAG" {
            value = self.scan_tag_directive_value(start)?;
            end = self.mark();
        } else {
            value = DirValue::None;
            end = self.mark();
            while !is_end(self.peek(0)?) {
                self.fwd(1)?;
            }
        }
        self.scan_directive_ignored_line(start)?;
        Ok(Token { tok: Tok::Directive { name, value }, start, end })
    }

    fn scan_directive_name(&mut self, start: Mark) -> R<String> {
        let mut length = 0usize;
        let mut ch = self.peek(length)?;
        while is_alnum_dash(ch) || (self.rt() && (ch == ':' || ch == '.')) {
            length = length.saturating_add(1);
            ch = self.peek(length)?;
        }
        if length == 0 {
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected alphabetic or numeric character, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        let value = self.r.prefix(length)?;
        self.fwd(length)?;
        let ch = self.peek(0)?;
        if !is_end_s(ch) {
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected alphabetic or numeric character, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        Ok(value)
    }

    fn scan_yaml_directive_value(&mut self, start: Mark) -> R<DirValue> {
        while self.peek(0)? == ' ' {
            self.fwd(1)?;
        }
        let major = self.scan_yaml_directive_number(start)?;
        if self.peek(0)? != '.' {
            let c = self.peek(0)?;
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected a digit or '.', but found {}", rc(c)),
                self.mark(),
            ));
        }
        self.fwd(1)?;
        let minor = self.scan_yaml_directive_number(start)?;
        let c = self.peek(0)?;
        if !is_end_s(c) {
            let what = if self.rt() { "'.'" } else { "' '" };
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected a digit or {what}, but found {}", rc(c)),
                self.mark(),
            ));
        }
        if self.rt() {
            self.yaml_version = Some((major, minor));
        }
        Ok(DirValue::Yaml(major, minor))
    }

    fn scan_yaml_directive_number(&mut self, start: Mark) -> R<u64> {
        let ch = self.peek(0)?;
        if !ch.is_ascii_digit() {
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected a digit, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        let mut length = 0usize;
        while self.peek(length)?.is_ascii_digit() {
            length = length.saturating_add(1);
        }
        let digits = self.r.prefix(length)?;
        self.fwd(length)?;
        let mut v: u64 = 0;
        for d in digits.chars() {
            v = v.saturating_mul(10).saturating_add(u64::from(d.to_digit(10).unwrap_or(0)));
        }
        Ok(v)
    }

    fn scan_tag_directive_value(&mut self, start: Mark) -> R<DirValue> {
        while self.peek(0)? == ' ' {
            self.fwd(1)?;
        }
        let handle = self.scan_tag_handle("directive", start)?;
        let ch = self.peek(0)?;
        if ch != ' ' {
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected ' ', but found {}", rc(ch)),
                self.mark(),
            ));
        }
        while self.peek(0)? == ' ' {
            self.fwd(1)?;
        }
        let prefix = self.scan_tag_uri("directive", start)?;
        let ch = self.peek(0)?;
        if !is_end_s(ch) {
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected ' ', but found {}", rc(ch)),
                self.mark(),
            ));
        }
        Ok(DirValue::Tag(handle, prefix))
    }

    fn scan_directive_ignored_line(&mut self, start: Mark) -> R<()> {
        while self.peek(0)? == ' ' {
            self.fwd(1)?;
        }
        if self.peek(0)? == '#' {
            while !is_end(self.peek(0)?) {
                self.fwd(1)?;
            }
        }
        let ch = self.peek(0)?;
        if !is_end(ch) {
            return Err(serr(
                Some("while scanning a directive"),
                Some(start),
                format!("expected a comment or a line break, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        self.scan_line_break()?;
        Ok(())
    }

    fn scan_anchor(&mut self, alias: bool) -> R<Token> {
        let start = self.mark();
        let name = if alias { "alias" } else { "anchor" };
        self.fwd(1)?;
        let mut length = 0usize;
        let mut ch = self.peek(length)?;
        loop {
            let ok = if self.rt() { check_anchorname_char(ch) } else { is_alnum_dash(ch) };
            if !ok {
                break;
            }
            length = length.saturating_add(1);
            ch = self.peek(length)?;
        }
        if length == 0 {
            return Err(serr(
                Some(&format!("while scanning an {name}")),
                Some(start),
                format!("expected alphabetic or numeric character, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        let value = self.r.prefix(length)?;
        self.fwd(length)?;
        let (ch, allowed) = if self.rt() {
            (ch, "\0 \t\r\n\u{85}\u{2028}\u{2029}?:,[]{}%@`")
        } else {
            (self.peek(0)?, "\0 \t\r\n\u{85}\u{2028}\u{2029}?:,]}%@`")
        };
        if !allowed.contains(ch) {
            return Err(serr(
                Some(&format!("while scanning an {name}")),
                Some(start),
                format!("expected alphabetic or numeric character, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        let end = self.mark();
        let tok = if alias { Tok::Alias(value) } else { Tok::Anchor(value) };
        Ok(Token { tok, start, end })
    }

    fn scan_tag(&mut self) -> R<Token> {
        let start = self.mark();
        let mut ch = self.peek(1)?;
        let mut short = "!";
        if self.rt() && ch == '!' {
            short = "!!";
            self.fwd(1)?;
            ch = self.peek(1)?;
        }
        let handle: Option<String>;
        let suffix: String;
        if ch == '<' {
            handle = None;
            self.fwd(2)?;
            suffix = self.scan_tag_uri("tag", start)?;
            if self.peek(0)? != '>' {
                let c = self.peek(0)?;
                let msg = if self.rt() { "expected '>' but found" } else { "expected '>', but found" };
                return Err(serr(Some("while parsing a tag"), Some(start), format!("{msg} {}", rc(c)), self.mark()));
            }
            self.fwd(1)?;
        } else if is_end_st(ch) {
            handle = None;
            suffix = short.to_owned();
            self.fwd(1)?;
        } else {
            let mut length = 1usize;
            let mut use_handle = false;
            while !is_end_s(ch) {
                if ch == '!' {
                    use_handle = true;
                    break;
                }
                length = length.saturating_add(1);
                ch = self.peek(length)?;
            }
            if use_handle {
                handle = Some(self.scan_tag_handle("tag", start)?);
            } else {
                handle = Some(short.to_owned());
                self.fwd(1)?;
            }
            suffix = self.scan_tag_uri("tag", start)?;
        }
        let ch = self.peek(0)?;
        if !is_end_s(ch) {
            return Err(serr(
                Some("while scanning a tag"),
                Some(start),
                format!("expected ' ', but found {}", rc(ch)),
                self.mark(),
            ));
        }
        let end = self.mark();
        Ok(Token { tok: Tok::Tag(handle, suffix), start, end })
    }

    fn scan_block_scalar(&mut self, style: char) -> R<Token> {
        let folded = style == '>';
        let mut chunks = String::new();
        let start = self.mark();
        self.fwd(1)?;
        let (chomping, increment) = self.scan_block_scalar_indicators(start)?;
        self.scan_block_scalar_ignored_line(start)?;
        let mut min_indent = self.indent.saturating_add(1);
        let (mut breaks, mut end, indent);
        if self.rt() {
            // ruamel: no forced minimum of 1 for top-level `|`/`>` without an indicator.
            if increment.is_none() {
                let (b, max_indent, e) = self.scan_block_scalar_indentation()?;
                breaks = b;
                end = e;
                indent = min_indent.max(max_indent);
            } else {
                if min_indent < 1 {
                    min_indent = 1;
                }
                indent = min_indent.saturating_add(increment.unwrap_or(0)).saturating_sub(1);
                let (b, e) = self.scan_block_scalar_breaks(indent)?;
                breaks = b;
                end = e;
            }
        } else {
            if min_indent < 1 {
                min_indent = 1;
            }
            if let Some(inc) = increment {
                indent = min_indent.saturating_add(inc).saturating_sub(1);
                let (b, e) = self.scan_block_scalar_breaks(indent)?;
                breaks = b;
                end = e;
            } else {
                let (b, max_indent, e) = self.scan_block_scalar_indentation()?;
                breaks = b;
                end = e;
                indent = min_indent.max(max_indent);
            }
        }
        let mut line_break = String::new();
        while self.col() == indent && self.peek(0)? != '\0' {
            for b in &breaks {
                chunks.push_str(b);
            }
            let leading_non_space = !matches!(self.peek(0)?, ' ' | '\t');
            let mut length = 0usize;
            while !is_end(self.peek(length)?) {
                length = length.saturating_add(1);
            }
            let text = self.r.prefix(length)?;
            chunks.push_str(&text);
            self.fwd(length)?;
            line_break = self.scan_line_break()?;
            let (b, e) = self.scan_block_scalar_breaks(indent)?;
            breaks = b;
            end = e;
            if self.rt() && min_indent == 0 && (self.check_document_start()? || self.check_document_end()?) {
                break;
            }
            if self.col() == indent && self.peek(0)? != '\0' {
                if self.rt() && folded && line_break == "\n" {
                    chunks.push('\u{7}');
                }
                if folded && line_break == "\n" && leading_non_space && !matches!(self.peek(0)?, ' ' | '\t') {
                    if breaks.is_empty() {
                        chunks.push(' ');
                    }
                } else {
                    chunks.push_str(&line_break);
                }
            } else {
                break;
            }
        }
        let mut trailing = false;
        if chomping != Some(false) {
            chunks.push_str(&line_break);
        }
        if chomping == Some(true) {
            for b in &breaks {
                chunks.push_str(b);
            }
        } else if !breaks.is_empty() {
            trailing = true;
        }
        let token = Token { tok: Tok::Scalar { value: chunks, plain: false, style: Some(style) }, start, end };
        if self.rt() && trailing {
            while self.scan_to_next_token_rt()?.is_some() {}
        }
        Ok(token)
    }

    fn scan_block_scalar_indicators(&mut self, start: Mark) -> R<(Option<bool>, Option<i64>)> {
        let mut chomping = None;
        let mut increment = None;
        let mut ch = self.peek(0)?;
        let zero_err = |m: Mark| {
            serr(
                Some("while scanning a block scalar"),
                Some(start),
                "expected indentation indicator in the range 1-9, but found 0",
                m,
            )
        };
        if ch == '+' || ch == '-' {
            chomping = Some(ch == '+');
            self.fwd(1)?;
            ch = self.peek(0)?;
            if let Some(d) = ch.to_digit(10) {
                if d == 0 {
                    return Err(zero_err(self.mark()));
                }
                increment = Some(i64::from(d));
                self.fwd(1)?;
            }
        } else if let Some(d) = ch.to_digit(10).filter(|_| ch.is_ascii_digit()) {
            if d == 0 {
                return Err(zero_err(self.mark()));
            }
            increment = Some(i64::from(d));
            self.fwd(1)?;
            ch = self.peek(0)?;
            if ch == '+' || ch == '-' {
                chomping = Some(ch == '+');
                self.fwd(1)?;
            }
        }
        let ch = self.peek(0)?;
        if !is_end_s(ch) {
            return Err(serr(
                Some("while scanning a block scalar"),
                Some(start),
                format!("expected chomping or indentation indicators, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        Ok((chomping, increment))
    }

    fn scan_block_scalar_ignored_line(&mut self, start: Mark) -> R<()> {
        while self.peek(0)? == ' ' {
            self.fwd(1)?;
        }
        if self.peek(0)? == '#' {
            while !is_end(self.peek(0)?) {
                self.fwd(1)?;
            }
        }
        let ch = self.peek(0)?;
        if !is_end(ch) {
            return Err(serr(
                Some("while scanning a block scalar"),
                Some(start),
                format!("expected a comment or a line break, but found {}", rc(ch)),
                self.mark(),
            ));
        }
        self.scan_line_break()?;
        Ok(())
    }

    fn scan_block_scalar_indentation(&mut self) -> R<(Vec<String>, i64, Mark)> {
        let mut chunks = Vec::new();
        let mut max_indent = 0i64;
        let mut first_indent = -1i64;
        let mut end = self.mark();
        loop {
            let c = self.peek(0)?;
            if !(c == ' ' || is_break(c)) {
                break;
            }
            if c != ' ' {
                if first_indent < 0 {
                    first_indent = self.col();
                }
                chunks.push(self.scan_line_break()?);
                end = self.mark();
            } else {
                self.fwd(1)?;
                if self.col() > max_indent {
                    max_indent = self.col();
                }
            }
        }
        if self.rt() && first_indent > 0 && max_indent > first_indent {
            return Err(Raw::context_only(
                YamlErrorKind::ScannerError,
                "more indented follow up line than first in a block scalar",
                self.mark(),
            ));
        }
        Ok((chunks, max_indent, end))
    }

    fn scan_block_scalar_breaks(&mut self, indent: i64) -> R<(Vec<String>, Mark)> {
        let mut chunks = Vec::new();
        let mut end = self.mark();
        while self.col() < indent && self.peek(0)? == ' ' {
            self.fwd(1)?;
        }
        while is_break(self.peek(0)?) {
            chunks.push(self.scan_line_break()?);
            end = self.mark();
            while self.col() < indent && self.peek(0)? == ' ' {
                self.fwd(1)?;
            }
        }
        Ok((chunks, end))
    }

    fn scan_flow_scalar(&mut self, quote: char) -> R<Token> {
        let double = quote == '"';
        let mut chunks = String::new();
        let start = self.mark();
        self.fwd(1)?;
        self.scan_flow_scalar_non_spaces(double, start, &mut chunks)?;
        while self.peek(0)? != quote {
            self.scan_flow_scalar_spaces(double, start, &mut chunks)?;
            self.scan_flow_scalar_non_spaces(double, start, &mut chunks)?;
        }
        self.fwd(1)?;
        let end = self.mark();
        Ok(Token { tok: Tok::Scalar { value: chunks, plain: false, style: Some(quote) }, start, end })
    }

    fn scan_flow_scalar_non_spaces(&mut self, double: bool, start: Mark, chunks: &mut String) -> R<()> {
        loop {
            let mut length = 0usize;
            loop {
                let c = self.peek(length)?;
                if c == '\'' || c == '"' || c == '\\' || is_end_st(c) {
                    break;
                }
                length = length.saturating_add(1);
            }
            if length > 0 {
                let t = self.r.prefix(length)?;
                chunks.push_str(&t);
                self.fwd(length)?;
            }
            let ch = self.peek(0)?;
            if !double && ch == '\'' && self.peek(1)? == '\'' {
                chunks.push('\'');
                self.fwd(2)?;
            } else if (double && ch == '\'') || (!double && (ch == '"' || ch == '\\')) {
                chunks.push(ch);
                self.fwd(1)?;
            } else if double && ch == '\\' {
                self.fwd(1)?;
                let ch = self.peek(0)?;
                let code_len = match ch {
                    'x' => Some(2usize),
                    'u' => Some(4),
                    'U' => Some(8),
                    _ => None, // CATCH-ALL: not a numeric escape
                };
                if let Some((_, rep)) = ESCAPE_REPLACEMENTS.iter().find(|(k, _)| *k == ch) {
                    chunks.push(*rep);
                    self.fwd(1)?;
                } else if let Some(n) = code_len {
                    self.fwd(1)?;
                    for k in 0..n {
                        let c = self.peek(k)?;
                        if !is_hex(c) {
                            let word = if self.rt() { "hexdecimal" } else { "hexadecimal" };
                            return Err(serr(
                                Some("while scanning a double-quoted scalar"),
                                Some(start),
                                format!("expected escape sequence of {n} {word} numbers, but found {}", rc(c)),
                                self.mark(),
                            ));
                        }
                    }
                    let hex = self.r.prefix(n)?;
                    let code = u32::from_str_radix(&hex, 16).unwrap_or(0);
                    match char::from_u32(code) {
                        Some(c) => chunks.push(c),
                        None if code <= 0x10ffff => {
                            return Err(Raw::plain(
                                YamlErrorKind::Unsupported,
                                format!("escape \\{ch}{hex} produces a lone surrogate, which a Rust String cannot hold"),
                            ));
                        }
                        None if code > 0x7fff_ffff => {
                            // chr() argument does not fit a C int.
                            return Err(Raw::plain(YamlErrorKind::OverflowError, "Python int too large to convert to C int"));
                        }
                        None => {
                            // chr() of an out-of-range code point.
                            return Err(Raw::plain(YamlErrorKind::ValueError, "chr() arg not in range(0x110000)"));
                        }
                    }
                    self.fwd(n)?;
                } else if is_break(ch) {
                    self.scan_line_break()?;
                    self.scan_flow_scalar_breaks(double, start, chunks)?;
                } else {
                    return Err(serr(
                        Some("while scanning a double-quoted scalar"),
                        Some(start),
                        format!("found unknown escape character {}", rc(ch)),
                        self.mark(),
                    ));
                }
            } else {
                return Ok(());
            }
        }
    }

    fn scan_flow_scalar_spaces(&mut self, double: bool, start: Mark, chunks: &mut String) -> R<()> {
        let mut length = 0usize;
        while matches!(self.peek(length)?, ' ' | '\t') {
            length = length.saturating_add(1);
        }
        let whitespaces = self.r.prefix(length)?;
        self.fwd(length)?;
        let ch = self.peek(0)?;
        if ch == '\0' {
            return Err(serr(
                Some("while scanning a quoted scalar"),
                Some(start),
                "found unexpected end of stream",
                self.mark(),
            ));
        } else if is_break(ch) {
            let line_break = self.scan_line_break()?;
            let mut breaks = String::new();
            let n = self.scan_flow_scalar_breaks(double, start, &mut breaks)?;
            if line_break != "\n" {
                chunks.push_str(&line_break);
            } else if n == 0 {
                chunks.push(' ');
            }
            chunks.push_str(&breaks);
        } else {
            chunks.push_str(&whitespaces);
        }
        Ok(())
    }

    /// Returns the number of breaks appended.
    fn scan_flow_scalar_breaks(&mut self, _double: bool, start: Mark, chunks: &mut String) -> R<usize> {
        let mut n = 0usize;
        loop {
            let prefix = self.r.prefix(3)?;
            if (prefix == "---" || prefix == "...") && is_end_st(self.peek(3)?) {
                return Err(serr(
                    Some("while scanning a quoted scalar"),
                    Some(start),
                    "found unexpected document separator",
                    self.mark(),
                ));
            }
            while matches!(self.peek(0)?, ' ' | '\t') {
                self.fwd(1)?;
            }
            if is_break(self.peek(0)?) {
                let b = self.scan_line_break()?;
                chunks.push_str(&b);
                n = n.saturating_add(1);
            } else {
                return Ok(n);
            }
        }
    }

    fn scan_plain(&mut self) -> R<Token> {
        let mut chunks = String::new();
        let start = self.mark();
        let mut end = start;
        let indent = self.indent.saturating_add(1);
        let mut spaces: Option<Vec<String>> = Some(Vec::new());
        loop {
            let mut length = 0usize;
            if self.peek(0)? == '#' {
                break;
            }
            let mut ch;
            loop {
                ch = self.peek(length)?;
                if self.rt() {
                    // Python peeks the next character only when `ch == ':'`.
                    let next_is_end = if ch == ':' { is_end_st(self.peek(length.saturating_add(1))?) } else { false };
                    // `if ch == ':' and next not in END: pass` / `elif ch == '?' and
                    // version != (1, 1): pass` / `elif <end condition>: break`.
                    let passes = (ch == ':' && !next_is_end) || (ch == '?' && self.pv() != (1, 1));
                    if !passes
                        && (is_end_st(ch)
                            || (!self.in_flow() && ch == ':' && next_is_end)
                            || (self.in_flow() && ",:?[]{}".contains(ch)))
                    {
                        break;
                    }
                } else {
                    let brk = is_end_st(ch)
                        || (ch == ':' && {
                            let next = self.peek(length.saturating_add(1))?;
                            is_end_st(next) || (self.in_flow() && ",[]{}".contains(next))
                        })
                        || (self.in_flow() && ",?[]{}".contains(ch));
                    if brk {
                        break;
                    }
                }
                length = length.saturating_add(1);
            }
            if self.rt() && self.in_flow() && ch == ':' {
                let next = self.peek(length.saturating_add(1))?;
                if !(is_end_st(next) || ",[]{}".contains(next)) {
                    self.fwd(length)?;
                    return Err(serr(
                        Some("while scanning a plain scalar"),
                        Some(start),
                        "found unexpected ':'",
                        self.mark(),
                    )
                    .with_note("Please check http://pyyaml.org/wiki/YAMLColonInFlowContext for details."));
                }
            }
            if length == 0 {
                break;
            }
            self.allow_simple_key = false;
            if let Some(sp) = &spaces {
                for s in sp {
                    chunks.push_str(s);
                }
            }
            let t = self.r.prefix(length)?;
            chunks.push_str(&t);
            self.fwd(length)?;
            end = self.mark();
            spaces = self.scan_plain_spaces()?;
            let stop = match &spaces {
                None => true,
                Some(s) => s.is_empty(),
            } || self.peek(0)? == '#'
                || (!self.in_flow() && self.col() < indent);
            if stop {
                break;
            }
        }
        Ok(Token { tok: Tok::Scalar { value: chunks, plain: true, style: None }, start, end })
    }

    /// `None` is Python's bare `return` (document separator found).
    fn scan_plain_spaces(&mut self) -> R<Option<Vec<String>>> {
        let mut chunks = Vec::new();
        let mut length = 0usize;
        while self.peek(length)? == ' ' {
            length = length.saturating_add(1);
        }
        let whitespaces = self.r.prefix(length)?;
        self.fwd(length)?;
        let ch = self.peek(0)?;
        if is_break(ch) {
            let line_break = self.scan_line_break()?;
            self.allow_simple_key = true;
            let prefix = self.r.prefix(3)?;
            if (prefix == "---" || prefix == "...") && is_end_st(self.peek(3)?) {
                return Ok(None);
            }
            let mut breaks = Vec::new();
            loop {
                let c = self.peek(0)?;
                if c == ' ' {
                    self.fwd(1)?;
                } else if is_break(c) {
                    breaks.push(self.scan_line_break()?);
                    let prefix = self.r.prefix(3)?;
                    if (prefix == "---" || prefix == "...") && is_end_st(self.peek(3)?) {
                        return Ok(None);
                    }
                } else {
                    break;
                }
            }
            if line_break != "\n" {
                chunks.push(line_break);
            } else if breaks.is_empty() {
                chunks.push(" ".to_owned());
            }
            chunks.extend(breaks);
        } else if !whitespaces.is_empty() {
            chunks.push(whitespaces);
        }
        Ok(Some(chunks))
    }

    fn scan_tag_handle(&mut self, name: &str, start: Mark) -> R<String> {
        let ctx = if self.rt() { format!("while scanning an {name}") } else { format!("while scanning a {name}") };
        let ch = self.peek(0)?;
        if ch != '!' {
            return Err(serr(Some(&ctx), Some(start), format!("expected '!', but found {}", rc(ch)), self.mark()));
        }
        let mut length = 1usize;
        let mut ch = self.peek(length)?;
        if ch != ' ' {
            while is_alnum_dash(ch) {
                length = length.saturating_add(1);
                ch = self.peek(length)?;
            }
            if ch != '!' {
                self.fwd(length)?;
                let msg = if self.rt() { "expected '!' but found" } else { "expected '!', but found" };
                return Err(serr(Some(&ctx), Some(start), format!("{msg} {}", rc(ch)), self.mark()));
            }
            length = length.saturating_add(1);
        }
        let value = self.r.prefix(length)?;
        self.fwd(length)?;
        Ok(value)
    }

    fn scan_tag_uri(&mut self, name: &str, start: Mark) -> R<String> {
        let mut chunks = String::new();
        let mut length = 0usize;
        let mut ch = self.peek(length)?;
        loop {
            let ok = ch.is_ascii_alphanumeric()
                || "-;/?:@&=+$,_.!~*'()[]%".contains(ch)
                || (self.rt() && self.pv() > (1, 1) && ch == '#');
            if !ok || ch == '\0' {
                break;
            }
            if ch == '%' {
                let t = self.r.prefix(length)?;
                chunks.push_str(&t);
                self.fwd(length)?;
                length = 0;
                let esc = self.scan_uri_escapes(name, start)?;
                chunks.push_str(&esc);
            } else {
                length = length.saturating_add(1);
            }
            ch = self.peek(length)?;
        }
        if length > 0 {
            let t = self.r.prefix(length)?;
            chunks.push_str(&t);
            self.fwd(length)?;
        }
        if chunks.is_empty() {
            let ctx = if self.rt() { format!("while parsing an {name}") } else { format!("while parsing a {name}") };
            return Err(serr(Some(&ctx), Some(start), format!("expected URI, but found {}", rc(ch)), self.mark()));
        }
        Ok(chunks)
    }

    fn scan_uri_escapes(&mut self, name: &str, start: Mark) -> R<String> {
        let ctx = if self.rt() { format!("while scanning an {name}") } else { format!("while scanning a {name}") };
        let mut codes: Vec<u8> = Vec::new();
        let mut raw = String::new();
        let mark = self.mark();
        while self.peek(0)? == '%' {
            raw.push('%');
            self.fwd(1)?;
            for k in 0..2 {
                let c = self.peek(k)?;
                if !is_hex(c) {
                    let word = if self.rt() { "hexdecimal" } else { "hexadecimal" };
                    return Err(serr(
                        Some(&ctx),
                        Some(start),
                        format!("expected URI escape sequence of 2 {word} numbers, but found {}", rc(c)),
                        self.mark(),
                    ));
                }
            }
            let hex = self.r.prefix(2)?;
            codes.push(u8::from_str_radix(&hex, 16).unwrap_or(0));
            raw.push_str(&hex);
            self.fwd(2)?;
        }
        if let Some(msg) = utf8_decode_error(&codes) {
            return Err(serr(Some(&ctx), Some(start), msg, mark));
        }
        if self.rt() {
            // RoundTripScanner keeps the escapes; Tag.uri_decoded_suffix decodes later.
            return Ok(raw);
        }
        Ok(String::from_utf8(codes).unwrap_or_default())
    }
}
