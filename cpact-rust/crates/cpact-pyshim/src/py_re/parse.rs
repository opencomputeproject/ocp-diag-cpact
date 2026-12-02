// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of CPython 3.11.9 `Lib/re/_parser.py`: pattern → AST, with the exact `re.error`
//! messages and positions, the parse-time warnings, group bookkeeping and widths; plus
//! `parse_template` for `sub()` replacement strings.
//!
//! Positions are code-point offsets into the pattern, like CPython's.

use indexmap::IndexMap;

use super::charset::{Category, SetItem};
use super::tables::{IS_ALPHA, MAXGROUPS, MAXREPEAT, XID_CONTINUE, XID_START};
use super::{ReError, ReWarning, flags as fl};
use crate::py_fmt::str_repr;
use crate::unicode_tables::IS_DECIMAL;

/// `MAXWIDTH` (`1 << 64`): the cap of `SubPattern.getwidth()`.
pub(crate) const MAXWIDTH: u128 = 1 << 64;
/// `_compiler.MAXCODE` for `CODESIZE == 4`.
pub(crate) const MAXCODE: u128 = (1 << 32) - 1;

const SPECIAL_CHARS: &str = ".\\[{()*+?^$|";
const REPEAT_CHARS: &str = "*+?{";
const WHITESPACE: &str = " \t\n\r\x0b\x0c";
const OCTDIGITS: &str = "01234567";
const HEXDIGITS: &str = "0123456789abcdefABCDEF";
/// Bound on `nested` (two per parenthesis level) that keeps the recursive parser, width
/// computation and emitter well inside the thread stack.
const MAX_NESTING: usize = 400;

/// AT codes (`AT_BEGINNING` etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum At {
    Beginning,
    BeginningString,
    End,
    EndString,
    Boundary,
    NonBoundary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepeatKind {
    /// `MAX_REPEAT` (greedy)
    Max,
    /// `MIN_REPEAT` (lazy)
    Min,
    /// `POSSESSIVE_REPEAT`
    Possessive,
}

impl RepeatKind {
    fn opname(self) -> &'static str {
        match self {
            RepeatKind::Max => "MAX_REPEAT",
            RepeatKind::Min => "MIN_REPEAT",
            RepeatKind::Possessive => "POSSESSIVE_REPEAT",
        }
    }
}

/// One `(op, av)` item of a `SubPattern`.
#[derive(Clone, Debug)]
pub(crate) enum Node {
    Literal(u32),
    NotLiteral(u32),
    Any,
    In(Vec<SetItem>),
    At(At),
    Branch(Vec<Vec<Node>>),
    Repeat { kind: RepeatKind, min: u64, max: u64, item: Vec<Node> },
    Subpattern { group: Option<usize>, add: u32, del: u32, p: Vec<Node> },
    Atomic(Vec<Node>),
    Assert { behind: bool, negate: bool, p: Vec<Node> },
    GroupRef(usize),
    GroupRefExists { group: usize, yes: Vec<Node>, no: Option<Vec<Node>> },
}

/// Python tuple equality of `(op, av)` for the common-prefix optimization: arguments
/// holding a `SubPattern` compare by identity, so they are never equal across items.
fn prefix_eq(a: &Node, b: &Node) -> bool {
    match (a, b) {
        (Node::Literal(x), Node::Literal(y)) | (Node::NotLiteral(x), Node::NotLiteral(y)) => x == y,
        (Node::Any, Node::Any) => true,
        (Node::In(x), Node::In(y)) => x == y,
        (Node::At(x), Node::At(y)) => x == y,
        (Node::GroupRef(x), Node::GroupRef(y)) => x == y,
        // CATCH-ALL: different ops, or ops whose argument contains a SubPattern.
        _ => false,
    }
}

/// A single tokenizer item: a character or a backslash escape (`"\\x"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tok {
    Ch(char),
    Esc(char),
}

impl Tok {
    fn len(self) -> usize {
        match self {
            Tok::Ch(_) => 1,
            Tok::Esc(_) => 2,
        }
    }

    fn text(self) -> String {
        match self {
            Tok::Ch(c) => c.to_string(),
            Tok::Esc(c) => format!("\\{c}"),
        }
    }

    fn ch(self) -> Option<char> {
        match self {
            Tok::Ch(c) => Some(c),
            Tok::Esc(_) => None,
        }
    }

    /// `str.isalpha()` of the token text.
    fn isalpha(self) -> bool {
        match self {
            Tok::Ch(c) => crate::py_re::charset::range_contains(IS_ALPHA, u32::from(c)),
            Tok::Esc(_) => false,
        }
    }

    fn is_in(self, set: &str) -> bool {
        self.ch().is_some_and(|c| set.contains(c))
    }
}

/// `re.error(msg, pattern, pos)`.
pub(crate) fn re_error(msg: impl Into<String>, pattern: &[char], pos: Option<usize>) -> ReError {
    let msg = msg.into();
    let Some(pos) = pos else {
        return ReError::Error { text: msg.clone(), msg, pos: None, lineno: None, colno: None };
    };
    let before = pattern.get(..pos.min(pattern.len())).unwrap_or(&[]);
    let lineno = before.iter().filter(|&&c| c == '\n').count().saturating_add(1);
    let colno = match before.iter().rposition(|&c| c == '\n') {
        Some(i) => pos.saturating_sub(i),
        None => pos.saturating_add(1),
    };
    let mut text = format!("{msg} at position {pos}");
    if pattern.contains(&'\n') {
        text = format!("{text} (line {lineno}, column {colno})");
    }
    ReError::Error { msg, pos: Some(pos), lineno: Some(lineno), colno: Some(colno), text }
}

struct Tokenizer<'a> {
    s: &'a [char],
    index: usize,
    next: Option<Tok>,
}

impl<'a> Tokenizer<'a> {
    fn new(s: &'a [char]) -> Result<Self, ReError> {
        let mut t = Tokenizer { s, index: 0, next: None };
        t.advance()?;
        Ok(t)
    }

    /// `Tokenizer.__next`.
    fn advance(&mut self) -> Result<(), ReError> {
        let Some(&c) = self.s.get(self.index) else {
            self.next = None;
            return Ok(());
        };
        if c == '\\' {
            let Some(&e) = self.s.get(self.index.saturating_add(1)) else {
                return Err(re_error("bad escape (end of pattern)", self.s, Some(self.s.len().saturating_sub(1))));
            };
            self.next = Some(Tok::Esc(e));
            self.index = self.index.saturating_add(2);
        } else {
            self.next = Some(Tok::Ch(c));
            self.index = self.index.saturating_add(1);
        }
        Ok(())
    }

    fn is(&self, c: char) -> bool {
        self.next == Some(Tok::Ch(c))
    }

    fn match_(&mut self, c: char) -> Result<bool, ReError> {
        if self.is(c) {
            self.advance()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn get(&mut self) -> Result<Option<Tok>, ReError> {
        let this = self.next;
        self.advance()?;
        Ok(this)
    }

    fn getwhile(&mut self, n: usize, charset: &str) -> Result<String, ReError> {
        let mut result = String::new();
        for _ in 0..n {
            match self.next {
                Some(Tok::Ch(c)) if charset.contains(c) => {
                    result.push(c);
                    self.advance()?;
                }
                // CATCH-ALL: end of pattern, an escape, or a character outside the set.
                _ => break,
            }
        }
        Ok(result)
    }

    fn getuntil(&mut self, terminator: char, name: &str) -> Result<String, ReError> {
        let mut result = String::new();
        let mut len: usize = 0;
        loop {
            let c = self.next;
            self.advance()?;
            match c {
                None => {
                    if result.is_empty() {
                        return Err(self.error(format!("missing {name}"), 0));
                    }
                    return Err(self.error(format!("missing {terminator}, unterminated name"), len));
                }
                Some(t) if t == Tok::Ch(terminator) => {
                    if result.is_empty() {
                        return Err(self.error(format!("missing {name}"), 1));
                    }
                    break;
                }
                Some(t) => {
                    result.push_str(&t.text());
                    len = len.saturating_add(t.len());
                }
            }
        }
        Ok(result)
    }

    fn tell(&self) -> usize {
        self.index.saturating_sub(self.next.map_or(0, Tok::len))
    }

    fn seek(&mut self, index: usize) -> Result<(), ReError> {
        self.index = index;
        self.advance()
    }

    fn error(&self, msg: impl Into<String>, offset: usize) -> ReError {
        re_error(msg, self.s, Some(self.tell().saturating_sub(offset)))
    }

    fn checkgroupname(&self, name: &str, offset: usize) -> Result<(), ReError> {
        if !isidentifier(name) {
            let msg = format!("bad character in group name {}", str_repr(name));
            return Err(self.error(msg, name.chars().count().saturating_add(offset)));
        }
        Ok(())
    }
}

/// `str.isidentifier()`.
pub(crate) fn isidentifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        None => false,
        Some(first) => {
            crate::py_re::charset::range_contains(XID_START, u32::from(first))
                && chars.all(|c| crate::py_re::charset::range_contains(XID_CONTINUE, u32::from(c)))
        }
    }
}

fn isdecimal(c: char) -> bool {
    crate::py_re::charset::range_contains(IS_DECIMAL, u32::from(c))
}

/// Value of a Unicode decimal digit (`Nd` ranges are runs of whole 0-9 blocks).
fn decimal_value(c: char) -> Option<u8> {
    let cp = u32::from(c);
    let &(lo, _) = IS_DECIMAL.iter().find(|&&(lo, hi)| lo <= cp && cp <= hi)?;
    u8::try_from(cp.checked_sub(lo)? % 10).ok()
}

/// Result of Python's `int(s)` for a base-10 string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PyInt {
    negative: bool,
    /// Decimal digits without leading zeros (`"0"` for zero).
    digits: String,
}

impl PyInt {
    /// `int(s)`: surrounding whitespace, a sign, Unicode decimal digits and single
    /// underscores between digits. `None` for `ValueError`.
    pub(crate) fn parse(s: &str) -> Option<PyInt> {
        let t = crate::py_str::strip(s);
        let (negative, body) = match t.chars().next() {
            Some('-') => (true, t.get(1..)?),
            Some('+') => (false, t.get(1..)?),
            _ => (false, t),
        };
        let mut digits = String::new();
        let mut prev_digit = false;
        for c in body.chars() {
            if c == '_' {
                if !prev_digit {
                    return None;
                }
                prev_digit = false;
                continue;
            }
            let d = decimal_value(c)?;
            digits.push(char::from(b'0'.saturating_add(d)));
            prev_digit = true;
        }
        if !prev_digit {
            return None;
        }
        let trimmed = digits.trim_start_matches('0');
        let digits = if trimmed.is_empty() { "0".to_owned() } else { trimmed.to_owned() };
        Some(PyInt { negative: negative && digits != "0", digits })
    }

    pub(crate) fn is_negative(&self) -> bool {
        self.negative
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    /// The value, or `None` when it does not fit a `u64` (or is negative).
    pub(crate) fn to_u64(&self) -> Option<u64> {
        if self.negative { None } else { self.digits.parse().ok() }
    }

    /// `"%d" % value`.
    pub(crate) fn text(&self) -> String {
        if self.negative { format!("-{}", self.digits) } else { self.digits.clone() }
    }
}

fn flag_value(c: char) -> Option<u32> {
    Some(match c {
        'i' => fl::IGNORECASE,
        'L' => fl::LOCALE,
        'm' => fl::MULTILINE,
        's' => fl::DOTALL,
        'x' => fl::VERBOSE,
        'a' => fl::ASCII,
        't' => fl::TEMPLATE,
        'u' => fl::UNICODE,
        // CATCH-ALL: not a key of `_parser.FLAGS`.
        _ => return None,
    })
}

fn tok_flag(t: Option<Tok>) -> Option<u32> {
    t.and_then(Tok::ch).and_then(flag_value)
}

const TYPE_FLAGS: u32 = fl::ASCII | fl::LOCALE | fl::UNICODE;
const GLOBAL_FLAGS: u32 = fl::DEBUG | fl::TEMPLATE;

/// Parser state (`_parser.State`).
pub(crate) struct State {
    pub(crate) flags: u32,
    pub(crate) groupdict: IndexMap<String, usize>,
    pub(crate) groupwidths: Vec<Option<(u128, u128)>>,
    lookbehindgroups: Option<usize>,
    grouprefpos: IndexMap<u64, usize>,
    pub(crate) warnings: Vec<ReWarning>,
}

impl State {
    pub(crate) fn groups(&self) -> usize {
        self.groupwidths.len()
    }

    fn opengroup(&mut self, name: Option<&str>) -> Result<usize, String> {
        let gid = self.groups();
        self.groupwidths.push(None);
        if u64::try_from(self.groups()).map_or(true, |g| g > MAXGROUPS) {
            return Err("too many groups".to_owned());
        }
        if let Some(name) = name {
            if let Some(&ogid) = self.groupdict.get(name) {
                return Err(format!(
                    "redefinition of group name {} as group {gid}; was group {ogid}",
                    str_repr(name)
                ));
            }
            self.groupdict.insert(name.to_owned(), gid);
        }
        Ok(gid)
    }

    fn checkgroup(&self, gid: u64) -> bool {
        usize::try_from(gid).ok().and_then(|g| self.groupwidths.get(g)).is_some_and(Option::is_some)
    }

    fn checklookbehindgroup(&self, gid: u64, source: &Tokenizer<'_>) -> Result<(), ReError> {
        if let Some(lbg) = self.lookbehindgroups {
            if !self.checkgroup(gid) {
                return Err(source.error("cannot refer to an open group", 0));
            }
            if u64::try_from(lbg).is_ok_and(|l| gid >= l) {
                return Err(source.error("cannot refer to group defined in the same lookbehind subpattern", 0));
            }
        }
        Ok(())
    }

    fn warn(&mut self, category: &'static str, message: String) {
        self.warnings.push(ReWarning { category, message });
    }
}

/// `SubPattern.getwidth()`.
pub(crate) fn width(seq: &[Node], groupwidths: &[Option<(u128, u128)>]) -> (u128, u128) {
    let mut lo: u128 = 0;
    let mut hi: u128 = 0;
    for node in seq {
        let (i, j) = match node {
            Node::Branch(items) => {
                let mut i = MAXWIDTH;
                let mut j = 0;
                for item in items {
                    let (l, h) = width(item, groupwidths);
                    i = i.min(l);
                    j = j.max(h);
                }
                (i, j)
            }
            Node::Atomic(p) | Node::Subpattern { p, .. } => width(p, groupwidths),
            Node::Repeat { min, max, item, .. } => {
                let (i, j) = width(item, groupwidths);
                lo = lo.saturating_add(i.saturating_mul(u128::from(*min)));
                if *max == MAXREPEAT && j > 0 {
                    hi = MAXWIDTH;
                } else {
                    hi = hi.saturating_add(j.saturating_mul(u128::from(*max)));
                }
                (0, 0)
            }
            Node::Literal(_) | Node::NotLiteral(_) | Node::Any | Node::In(_) => (1, 1),
            Node::GroupRef(g) => groupwidths.get(*g).copied().flatten().unwrap_or((0, 0)),
            Node::GroupRefExists { yes, no, .. } => {
                let (mut i, mut j) = width(yes, groupwidths);
                match no {
                    Some(no) => {
                        let (l, h) = width(no, groupwidths);
                        i = i.min(l);
                        j = j.max(h);
                    }
                    None => i = 0,
                }
                (i, j)
            }
            Node::At(_) | Node::Assert { .. } => (0, 0),
        };
        lo = lo.saturating_add(i);
        hi = hi.saturating_add(j);
    }
    (lo.min(MAXWIDTH), hi.min(MAXWIDTH))
}

struct Parser<'a, 's> {
    src: Tokenizer<'a>,
    state: &'s mut State,
}

/// Parsed pattern (`_parser.parse` result).
pub(crate) struct Parsed {
    pub(crate) seq: Vec<Node>,
    pub(crate) state: State,
}

/// `_parser.parse(str, flags)` followed by `fix_flags`. Warnings issued before an
/// error are still reported (CPython emits them as it goes).
pub(crate) fn parse(pattern: &[char], flags: u32, warnings: &mut Vec<ReWarning>) -> Result<Parsed, ReError> {
    let mut state = State {
        flags,
        groupdict: IndexMap::new(),
        groupwidths: vec![None],
        lookbehindgroups: None,
        grouprefpos: IndexMap::new(),
        warnings: Vec::new(),
    };
    let result = parse_inner(pattern, flags, &mut state);
    warnings.append(&mut state.warnings);
    result.map(|seq| Parsed { seq, state })
}

fn parse_inner(pattern: &[char], flags: u32, state: &mut State) -> Result<Vec<Node>, ReError> {
    let src = Tokenizer::new(pattern)?;
    let mut p = Parser { src, state };
    let seq = p.parse_sub(flags & fl::VERBOSE != 0, 0)?;
    p.state.flags = fix_flags(p.state.flags)?;
    if p.src.next.is_some() {
        return Err(p.src.error("unbalanced parenthesis", 0));
    }
    let groups = u64::try_from(p.state.groups()).unwrap_or(u64::MAX);
    for (&g, &pos) in &p.state.grouprefpos {
        if g >= groups {
            return Err(re_error(format!("invalid group reference {g}"), pattern, Some(pos)));
        }
    }
    Ok(seq)
}

fn fix_flags(mut flags: u32) -> Result<u32, ReError> {
    if flags & fl::LOCALE != 0 {
        return Err(ReError::Value("cannot use LOCALE flag with a str pattern".to_owned()));
    }
    if flags & fl::ASCII == 0 {
        flags |= fl::UNICODE;
    } else if flags & fl::UNICODE != 0 {
        return Err(ReError::Value("ASCII and UNICODE flags are incompatible".to_owned()));
    }
    Ok(flags)
}

/// Result of an escape (`_escape` / `_class_escape`).
enum Code {
    Literal(u32),
    In(Category),
    At(At),
    GroupRef(usize),
}

fn category_escape(c: char) -> Option<Code> {
    Some(match c {
        'A' => Code::At(At::BeginningString),
        'b' => Code::At(At::Boundary),
        'B' => Code::At(At::NonBoundary),
        'd' => Code::In(Category::Digit),
        'D' => Code::In(Category::NotDigit),
        's' => Code::In(Category::Space),
        'S' => Code::In(Category::NotSpace),
        'w' => Code::In(Category::Word),
        'W' => Code::In(Category::NotWord),
        'Z' => Code::At(At::EndString),
        // CATCH-ALL: not a key of `_parser.CATEGORIES`.
        _ => return None,
    })
}

fn simple_escape(c: char) -> Option<u32> {
    Some(match c {
        'a' => 0x07,
        'b' => 0x08,
        'f' => 0x0C,
        'n' => 0x0A,
        'r' => 0x0D,
        't' => 0x09,
        'v' => 0x0B,
        '\\' => 0x5C,
        // CATCH-ALL: not a key of `_parser.ESCAPES`.
        _ => return None,
    })
}

fn int_radix(digits: &str, radix: u32) -> Option<u32> {
    u32::from_str_radix(digits, radix).ok()
}

impl Parser<'_, '_> {
    fn warn(&mut self, category: &'static str, message: String) {
        self.state.warn(category, message);
    }

    /// The `\x`, `\u`, `\U`, `\N` branches shared by `_escape` and `_class_escape`.
    /// `Ok(None)`: not one of them. `Err(None)`: the `ValueError` path ("bad escape").
    fn hex_escape(&mut self, c: char, escape: &mut String) -> Result<Option<Code>, Option<ReError>> {
        let (digits, total) = match c {
            'x' => (2, 4),
            'u' => (4, 6),
            'U' => (8, 10),
            'N' => {
                if !self.src.match_('{').map_err(Some)? {
                    return Err(Some(self.src.error("missing {", 0)));
                }
                let name = self.src.getuntil('}', "character name").map_err(Some)?;
                // c = ord(unicodedata.lookup(charname)); KeyError/TypeError (no such
                // name, a named sequence) -> "undefined character name %r".
                return match crate::py_unicodedata::lookup_name(&name) {
                    Some(ch) => Ok(Some(Code::Literal(u32::from(ch)))),
                    None => {
                        let len = name.chars().count().saturating_add(4);
                        Err(Some(self.src.error(
                            format!("undefined character name {}", crate::py_fmt::str_repr(&name)),
                            len,
                        )))
                    }
                };
            }
            // CATCH-ALL: not a hexadecimal or named escape.
            _ => return Ok(None),
        };
        let more = self.src.getwhile(digits, HEXDIGITS).map_err(Some)?;
        escape.push_str(&more);
        let len = escape.chars().count();
        if len != total {
            return Err(Some(self.src.error(format!("incomplete escape {escape}"), len)));
        }
        let value = int_radix(escape.get(2..).unwrap_or(""), 16).ok_or(None)?;
        if c == 'U' && value > 0x10_FFFF {
            // `chr(c)` raises ValueError.
            return Err(None);
        }
        Ok(Some(Code::Literal(value)))
    }

    /// `_class_escape`.
    fn class_escape(&mut self, e: char) -> Result<Code, ReError> {
        if let Some(v) = simple_escape(e) {
            return Ok(Code::Literal(v));
        }
        if let Some(code @ Code::In(_)) = category_escape(e) {
            return Ok(code);
        }
        let mut escape = format!("\\{e}");
        match self.hex_escape(e, &mut escape) {
            Ok(Some(code)) => return Ok(code),
            Err(Some(err)) => return Err(err),
            Err(None) => return Err(self.bad_escape(&escape)),
            Ok(None) => {}
        }
        if OCTDIGITS.contains(e) {
            let more = self.src.getwhile(2, OCTDIGITS)?;
            escape.push_str(&more);
            let c = int_radix(escape.get(1..).unwrap_or(""), 8).unwrap_or(0);
            if c > 0o377 {
                let len = escape.chars().count();
                return Err(self.src.error(format!("octal escape value {escape} outside of range 0-0o377"), len));
            }
            return Ok(Code::Literal(c));
        }
        if e.is_ascii_digit() {
            return Err(self.bad_escape(&escape));
        }
        if e.is_ascii_alphabetic() {
            return Err(self.bad_escape(&escape));
        }
        Ok(Code::Literal(u32::from(e)))
    }

    fn bad_escape(&self, escape: &str) -> ReError {
        self.src.error(format!("bad escape {escape}"), escape.chars().count())
    }

    /// `_escape`.
    fn escape(&mut self, e: char) -> Result<Code, ReError> {
        if let Some(code) = category_escape(e) {
            return Ok(code);
        }
        if let Some(v) = simple_escape(e) {
            return Ok(Code::Literal(v));
        }
        let mut escape = format!("\\{e}");
        match self.hex_escape(e, &mut escape) {
            Ok(Some(code)) => return Ok(code),
            Err(Some(err)) => return Err(err),
            Err(None) => return Err(self.bad_escape(&escape)),
            Ok(None) => {}
        }
        if e == '0' {
            let more = self.src.getwhile(2, OCTDIGITS)?;
            escape.push_str(&more);
            return Ok(Code::Literal(int_radix(escape.get(1..).unwrap_or(""), 8).unwrap_or(0)));
        }
        if e.is_ascii_digit() {
            if let Some(Tok::Ch(d)) = self.src.next
                && d.is_ascii_digit()
            {
                self.src.advance()?;
                escape.push(d);
                let is_oct = |c: char| OCTDIGITS.contains(c);
                if is_oct(e) && is_oct(d) && self.src.next.is_some_and(|t| t.is_in(OCTDIGITS)) {
                    if let Some(Tok::Ch(d2)) = self.src.get()? {
                        escape.push(d2);
                    }
                    let c = int_radix(escape.get(1..).unwrap_or(""), 8).unwrap_or(0);
                    if c > 0o377 {
                        let len = escape.chars().count();
                        return Err(self.src.error(format!("octal escape value {escape} outside of range 0-0o377"), len));
                    }
                    return Ok(Code::Literal(c));
                }
            }
            let group: usize = escape.get(1..).and_then(|d| d.parse().ok()).unwrap_or(usize::MAX);
            let len = escape.chars().count();
            if group < self.state.groups() {
                let g64 = u64::try_from(group).unwrap_or(u64::MAX);
                if !self.state.checkgroup(g64) {
                    return Err(self.src.error("cannot refer to an open group", len));
                }
                self.state.checklookbehindgroup(g64, &self.src)?;
                return Ok(Code::GroupRef(group));
            }
            return Err(self.src.error(format!("invalid group reference {group}"), len.saturating_sub(1)));
        }
        if e.is_ascii_alphabetic() {
            return Err(self.bad_escape(&escape));
        }
        Ok(Code::Literal(u32::from(e)))
    }

    /// `_parse_sub`.
    fn parse_sub(&mut self, verbose: bool, nested: usize) -> Result<Vec<Node>, ReError> {
        if nested > MAX_NESTING {
            // CPython raises RecursionError somewhere past ~300 levels (it depends on the
            // caller's stack depth); the engine rejects far shallower nesting anyway.
            return Err(ReError::Unsupported("maximum recursion depth exceeded".to_owned()));
        }
        let mut verbose = verbose;
        let mut items: Vec<Vec<Node>> = Vec::new();
        loop {
            let first = nested == 0 && items.is_empty();
            items.push(self.parse(verbose, nested.saturating_add(1), first)?);
            if !self.src.match_('|')? {
                break;
            }
            if nested == 0 {
                verbose = self.state.flags & fl::VERBOSE != 0;
            }
        }
        if items.len() == 1 {
            return Ok(items.pop().unwrap_or_default());
        }
        let mut subpattern: Vec<Node> = Vec::new();
        // check if all items share a common prefix
        loop {
            let mut prefix: Option<&Node> = None;
            let mut common = true;
            for item in &items {
                let Some(head) = item.first() else {
                    common = false;
                    break;
                };
                match prefix {
                    None => prefix = Some(head),
                    Some(p) if !prefix_eq(p, head) => {
                        common = false;
                        break;
                    }
                    Some(_) => {}
                }
            }
            if !common {
                break;
            }
            let mut head = None;
            for item in &mut items {
                if !item.is_empty() {
                    head = Some(item.remove(0));
                }
            }
            match head {
                Some(h) => subpattern.push(h),
                None => break,
            }
        }
        // check if the branch can be replaced by a character set
        let mut set: Vec<SetItem> = Vec::new();
        let mut all_set = true;
        for item in &items {
            match item.as_slice() {
                [Node::Literal(c)] => set.push(SetItem::Literal(*c)),
                [Node::In(av)] if !matches!(av.first(), Some(SetItem::Negate)) => set.extend(av.iter().copied()),
                _ => {
                    all_set = false;
                    break;
                }
            }
        }
        if all_set {
            subpattern.push(Node::In(uniq(set)));
            return Ok(subpattern);
        }
        subpattern.push(Node::Branch(items));
        Ok(subpattern)
    }

    /// `_parse`.
    fn parse(&mut self, verbose: bool, nested: usize, first: bool) -> Result<Vec<Node>, ReError> {
        let mut verbose = verbose;
        let mut subpattern: Vec<Node> = Vec::new();
        while let Some(this) = self.src.next {
            if this == Tok::Ch('|') || this == Tok::Ch(')') {
                break;
            }
            self.src.advance()?;
            if verbose {
                if this.is_in(WHITESPACE) {
                    continue;
                }
                if this == Tok::Ch('#') {
                    loop {
                        match self.src.get()? {
                            None | Some(Tok::Ch('\n')) => break,
                            Some(_) => {}
                        }
                    }
                    continue;
                }
            }
            let c = match this {
                Tok::Esc(e) => {
                    let node = match self.escape(e)? {
                        Code::Literal(v) => Node::Literal(v),
                        Code::In(cat) => Node::In(vec![SetItem::Category(cat)]),
                        Code::At(at) => Node::At(at),
                        Code::GroupRef(g) => Node::GroupRef(g),
                    };
                    subpattern.push(node);
                    continue;
                }
                Tok::Ch(c) => c,
            };
            if !SPECIAL_CHARS.contains(c) {
                subpattern.push(Node::Literal(u32::from(c)));
            } else if c == '[' {
                subpattern.push(self.parse_set(nested)?);
            } else if REPEAT_CHARS.contains(c) {
                if !self.parse_repeat(c, this, &mut subpattern)? {
                    continue;
                }
            } else if c == '.' {
                subpattern.push(Node::Any);
            } else if c == '(' {
                if let Some(node) = self.parse_group(&mut verbose, nested, first, subpattern.is_empty())? {
                    subpattern.push(node);
                }
            } else if c == '^' {
                subpattern.push(Node::At(At::Beginning));
            } else if c == '$' {
                subpattern.push(Node::At(At::End));
            }
        }
        // unpack non-capturing groups
        let mut out = Vec::with_capacity(subpattern.len());
        for node in subpattern {
            match node {
                Node::Subpattern { group: None, add: 0, del: 0, p } => out.extend(p),
                other => out.push(other),
            }
        }
        Ok(out)
    }

    fn parse_set(&mut self, nested: usize) -> Result<Node, ReError> {
        let _ = nested;
        let here = self.src.tell().saturating_sub(1);
        let mut set: Vec<SetItem> = Vec::new();
        if self.src.is('[') {
            let pos = self.src.tell();
            self.warn("FutureWarning", format!("Possible nested set at position {pos}"));
        }
        let negate = self.src.match_('^')?;
        loop {
            let Some(this) = self.src.get()? else {
                let off = self.src.tell().saturating_sub(here);
                return Err(self.src.error("unterminated character set", off));
            };
            if this == Tok::Ch(']') && !set.is_empty() {
                break;
            }
            let code1 = match this {
                Tok::Esc(e) => self.class_escape(e)?,
                Tok::Ch(c) => {
                    if !set.is_empty() && "-&~|".contains(c) && self.src.next == Some(this) {
                        let kind = match c {
                            '-' => "difference",
                            '&' => "intersection",
                            '~' => "symmetric difference",
                            _ => "union",
                        };
                        let pos = self.src.tell().saturating_sub(1);
                        self.warn("FutureWarning", format!("Possible set {kind} at position {pos}"));
                    }
                    Code::Literal(u32::from(c))
                }
            };
            if self.src.match_('-')? {
                let Some(that) = self.src.get()? else {
                    let off = self.src.tell().saturating_sub(here);
                    return Err(self.src.error("unterminated character set", off));
                };
                if that == Tok::Ch(']') {
                    set.push(code_set_item(code1));
                    set.push(SetItem::Literal(u32::from('-')));
                    break;
                }
                let code2 = match that {
                    Tok::Esc(e) => self.class_escape(e)?,
                    Tok::Ch(c) => {
                        if c == '-' {
                            let pos = self.src.tell().saturating_sub(2);
                            self.warn("FutureWarning", format!("Possible set difference at position {pos}"));
                        }
                        Code::Literal(u32::from(c))
                    }
                };
                let range_err = |p: &Self| {
                    let msg = format!("bad character range {}-{}", this.text(), that.text());
                    p.src.error(msg, this.len().saturating_add(1).saturating_add(that.len()))
                };
                let (Code::Literal(lo), Code::Literal(hi)) = (code1, code2) else {
                    return Err(range_err(self));
                };
                if hi < lo {
                    return Err(range_err(self));
                }
                set.push(SetItem::Range(lo, hi));
            } else {
                set.push(code_set_item(code1));
            }
        }
        let mut set = uniq(set);
        if let [SetItem::Literal(c)] = set.as_slice() {
            return Ok(if negate { Node::NotLiteral(*c) } else { Node::Literal(*c) });
        }
        if negate {
            set.insert(0, SetItem::Negate);
        }
        Ok(Node::In(set))
    }

    /// Repeat operators. `Ok(false)`: `{` was a literal (`continue` in CPython).
    fn parse_repeat(&mut self, c: char, this: Tok, subpattern: &mut Vec<Node>) -> Result<bool, ReError> {
        let here = self.src.tell();
        let (min, max) = match c {
            '?' => (0, 1),
            '*' => (0, MAXREPEAT),
            '+' => (1, MAXREPEAT),
            _ => {
                if self.src.is('}') {
                    subpattern.push(Node::Literal(u32::from('{')));
                    return Ok(false);
                }
                let mut lo = String::new();
                let mut hi = String::new();
                while let Some(Tok::Ch(d)) = self.src.next {
                    if !d.is_ascii_digit() {
                        break;
                    }
                    lo.push(d);
                    self.src.advance()?;
                }
                if self.src.match_(',')? {
                    while let Some(Tok::Ch(d)) = self.src.next {
                        if !d.is_ascii_digit() {
                            break;
                        }
                        hi.push(d);
                        self.src.advance()?;
                    }
                } else {
                    hi.clone_from(&lo);
                }
                if !self.src.match_('}')? {
                    subpattern.push(Node::Literal(u32::from('{')));
                    self.src.seek(here)?;
                    return Ok(false);
                }
                let too_large = || ReError::Overflow("the repetition number is too large".to_owned());
                let mut min = 0;
                let mut max = MAXREPEAT;
                if !lo.is_empty() {
                    min = lo.parse::<u64>().unwrap_or(u64::MAX);
                    if min >= MAXREPEAT {
                        return Err(too_large());
                    }
                }
                if !hi.is_empty() {
                    max = hi.parse::<u64>().unwrap_or(u64::MAX);
                    if max >= MAXREPEAT {
                        return Err(too_large());
                    }
                    if max < min {
                        let off = self.src.tell().saturating_sub(here);
                        return Err(self.src.error("min repeat greater than max repeat", off));
                    }
                }
                (min, max)
            }
        };
        let off = self.src.tell().saturating_sub(here).saturating_add(this.len());
        match subpattern.last() {
            None | Some(Node::At(_)) => return Err(self.src.error("nothing to repeat", off)),
            Some(Node::Repeat { .. }) => return Err(self.src.error("multiple repeat", off)),
            Some(_) => {}
        }
        let item = match subpattern.pop() {
            Some(Node::Subpattern { group: None, add: 0, del: 0, p }) => p,
            Some(other) => vec![other],
            None => Vec::new(),
        };
        let kind = if self.src.match_('?')? {
            RepeatKind::Min
        } else if self.src.match_('+')? {
            RepeatKind::Possessive
        } else {
            RepeatKind::Max
        };
        subpattern.push(Node::Repeat { kind, min, max, item });
        Ok(true)
    }

    /// `(` ... `)`. `Ok(None)`: nothing appended (comments, global flags).
    fn parse_group(
        &mut self,
        verbose: &mut bool,
        nested: usize,
        first: bool,
        subpattern_empty: bool,
    ) -> Result<Option<Node>, ReError> {
        let start = self.src.tell().saturating_sub(1);
        let mut capture = true;
        let mut atomic = false;
        let mut name: Option<String> = None;
        let mut add_flags = 0;
        let mut del_flags = 0;
        if self.src.match_('?')? {
            let Some(ch) = self.src.get()? else {
                return Err(self.src.error("unexpected end of pattern", 0));
            };
            match ch {
                Tok::Ch('P') => {
                    if self.src.match_('<')? {
                        let n = self.src.getuntil('>', "group name")?;
                        self.src.checkgroupname(&n, 1)?;
                        name = Some(n);
                    } else if self.src.match_('=')? {
                        let n = self.src.getuntil(')', "group name")?;
                        self.src.checkgroupname(&n, 1)?;
                        let off = n.chars().count().saturating_add(1);
                        let Some(&gid) = self.state.groupdict.get(&n) else {
                            return Err(self.src.error(format!("unknown group name {}", str_repr(&n)), off));
                        };
                        let g64 = u64::try_from(gid).unwrap_or(u64::MAX);
                        if !self.state.checkgroup(g64) {
                            return Err(self.src.error("cannot refer to an open group", off));
                        }
                        self.state.checklookbehindgroup(g64, &self.src)?;
                        return Ok(Some(Node::GroupRef(gid)));
                    } else {
                        let Some(ch) = self.src.get()? else {
                            return Err(self.src.error("unexpected end of pattern", 0));
                        };
                        let off = ch.len().saturating_add(2);
                        return Err(self.src.error(format!("unknown extension ?P{}", ch.text()), off));
                    }
                }
                Tok::Ch(':') => capture = false,
                Tok::Ch('#') => {
                    loop {
                        if self.src.next.is_none() {
                            let off = self.src.tell().saturating_sub(start);
                            return Err(self.src.error("missing ), unterminated comment", off));
                        }
                        if self.src.get()? == Some(Tok::Ch(')')) {
                            break;
                        }
                    }
                    return Ok(None);
                }
                Tok::Ch(c @ ('=' | '!' | '<')) => return self.parse_lookaround(c, start, *verbose, nested).map(Some),
                Tok::Ch('(') => return self.parse_conditional(start, *verbose, nested).map(Some),
                Tok::Ch('>') => {
                    capture = false;
                    atomic = true;
                }
                Tok::Ch(c) if flag_value(c).is_some() || c == '-' => {
                    match self.parse_flags(ch)? {
                        None => {
                            if !first || !subpattern_empty {
                                let off = self.src.tell().saturating_sub(start);
                                return Err(self.src.error("global flags not at the start of the expression", off));
                            }
                            *verbose = self.state.flags & fl::VERBOSE != 0;
                            return Ok(None);
                        }
                        Some((a, d)) => {
                            add_flags = a;
                            del_flags = d;
                            capture = false;
                        }
                    }
                }
                other => {
                    let off = other.len().saturating_add(1);
                    return Err(self.src.error(format!("unknown extension ?{}", other.text()), off));
                }
            }
        }
        let group = if capture {
            match self.state.opengroup(name.as_deref()) {
                Ok(g) => Some(g),
                Err(msg) => {
                    let off = name.as_deref().map_or(0, |n| n.chars().count()).saturating_add(1);
                    return Err(self.src.error(msg, off));
                }
            }
        } else {
            None
        };
        let sub_verbose = (*verbose || add_flags & fl::VERBOSE != 0) && del_flags & fl::VERBOSE == 0;
        let p = self.parse_sub(sub_verbose, nested.saturating_add(1))?;
        if !self.src.match_(')')? {
            let off = self.src.tell().saturating_sub(start);
            return Err(self.src.error("missing ), unterminated subpattern", off));
        }
        if let Some(g) = group {
            let w = width(&p, &self.state.groupwidths);
            if let Some(slot) = self.state.groupwidths.get_mut(g) {
                *slot = Some(w);
            }
        }
        Ok(Some(if atomic { Node::Atomic(p) } else { Node::Subpattern { group, add: add_flags, del: del_flags, p } }))
    }

    fn parse_lookaround(&mut self, c: char, start: usize, verbose: bool, nested: usize) -> Result<Node, ReError> {
        let mut ch = c;
        let mut behind = false;
        let mut saved_lookbehind: Option<Option<usize>> = None;
        if c == '<' {
            let Some(t) = self.src.get()? else {
                return Err(self.src.error("unexpected end of pattern", 0));
            };
            match t {
                Tok::Ch(x @ ('=' | '!')) => ch = x,
                other => {
                    let off = other.len().saturating_add(2);
                    return Err(self.src.error(format!("unknown extension ?<{}", other.text()), off));
                }
            }
            behind = true;
            let lookbehindgroups = self.state.lookbehindgroups;
            if lookbehindgroups.is_none() {
                self.state.lookbehindgroups = Some(self.state.groups());
            }
            saved_lookbehind = Some(lookbehindgroups);
        }
        let p = self.parse_sub(verbose, nested.saturating_add(1))?;
        if let Some(None) = saved_lookbehind {
            self.state.lookbehindgroups = None;
        }
        if !self.src.match_(')')? {
            let off = self.src.tell().saturating_sub(start);
            return Err(self.src.error("missing ), unterminated subpattern", off));
        }
        Ok(Node::Assert { behind, negate: ch == '!', p })
    }

    fn parse_conditional(&mut self, start: usize, verbose: bool, nested: usize) -> Result<Node, ReError> {
        let condname = self.src.getuntil(')', "group name")?;
        let off = condname.chars().count().saturating_add(1);
        let condgroup: u64;
        if isidentifier(&condname) {
            self.src.checkgroupname(&condname, 1)?;
            let Some(&g) = self.state.groupdict.get(&condname) else {
                return Err(self.src.error(format!("unknown group name {}", str_repr(&condname)), off));
            };
            condgroup = u64::try_from(g).unwrap_or(u64::MAX);
        } else {
            let bad = |p: &Self| p.src.error(format!("bad character in group name {}", str_repr(&condname)), off);
            let Some(value) = PyInt::parse(&condname) else {
                return Err(bad(self));
            };
            if value.is_negative() {
                return Err(bad(self));
            }
            if value.is_zero() {
                return Err(self.src.error("bad group number", off));
            }
            let g = value.to_u64().unwrap_or(u64::MAX);
            if g >= MAXGROUPS {
                return Err(self.src.error(format!("invalid group reference {}", value.text()), off));
            }
            condgroup = g;
            let pos = self.src.tell().saturating_sub(off);
            self.state.grouprefpos.entry(condgroup).or_insert(pos);
            if !(condname.chars().all(isdecimal) && condname.is_ascii()) {
                let msg = format!("bad character in group name {} at position {pos}", str_repr(&condname));
                self.warn("DeprecationWarning", msg);
            }
        }
        self.state.checklookbehindgroup(condgroup, &self.src)?;
        let item_yes = self.parse(verbose, nested.saturating_add(1), false)?;
        let item_no = if self.src.match_('|')? {
            let no = self.parse(verbose, nested.saturating_add(1), false)?;
            if self.src.is('|') {
                return Err(self.src.error("conditional backref with more than two branches", 0));
            }
            Some(no)
        } else {
            None
        };
        if !self.src.match_(')')? {
            let off = self.src.tell().saturating_sub(start);
            return Err(self.src.error("missing ), unterminated subpattern", off));
        }
        let group = usize::try_from(condgroup).unwrap_or(usize::MAX);
        Ok(Node::GroupRefExists { group, yes: item_yes, no: item_no })
    }

    /// `_parse_flags`. `None`: global flags (`(?x)`).
    fn parse_flags(&mut self, first: Tok) -> Result<Option<(u32, u32)>, ReError> {
        let mut add_flags: u32 = 0;
        let mut del_flags: u32 = 0;
        let mut ch = Some(first);
        if first != Tok::Ch('-') {
            loop {
                let flag = tok_flag(ch).unwrap_or(0);
                if ch == Some(Tok::Ch('L')) {
                    return Err(self.src.error("bad inline flags: cannot use 'L' flag with a str pattern", 0));
                }
                add_flags |= flag;
                if flag & TYPE_FLAGS != 0 && add_flags & TYPE_FLAGS != flag {
                    return Err(self.src.error("bad inline flags: flags 'a', 'u' and 'L' are incompatible", 0));
                }
                ch = self.src.get()?;
                let Some(t) = ch else {
                    return Err(self.src.error("missing -, : or )", 0));
                };
                if t.is_in(")-:") {
                    break;
                }
                if tok_flag(ch).is_none() {
                    let msg = if t.isalpha() { "unknown flag" } else { "missing -, : or )" };
                    return Err(self.src.error(msg, t.len()));
                }
            }
        }
        if ch == Some(Tok::Ch(')')) {
            self.state.flags |= add_flags;
            return Ok(None);
        }
        if add_flags & GLOBAL_FLAGS != 0 {
            return Err(self.src.error("bad inline flags: cannot turn on global flag", 1));
        }
        if ch == Some(Tok::Ch('-')) {
            ch = self.src.get()?;
            let Some(t) = ch else {
                return Err(self.src.error("missing flag", 0));
            };
            if tok_flag(ch).is_none() {
                let msg = if t.isalpha() { "unknown flag" } else { "missing flag" };
                return Err(self.src.error(msg, t.len()));
            }
            loop {
                let flag = tok_flag(ch).unwrap_or(0);
                if flag & TYPE_FLAGS != 0 {
                    return Err(self.src.error("bad inline flags: cannot turn off flags 'a', 'u' and 'L'", 0));
                }
                del_flags |= flag;
                ch = self.src.get()?;
                let Some(t) = ch else {
                    return Err(self.src.error("missing :", 0));
                };
                if t == Tok::Ch(':') {
                    break;
                }
                if tok_flag(ch).is_none() {
                    let msg = if t.isalpha() { "unknown flag" } else { "missing :" };
                    return Err(self.src.error(msg, t.len()));
                }
            }
        }
        if del_flags & GLOBAL_FLAGS != 0 {
            return Err(self.src.error("bad inline flags: cannot turn off global flag", 1));
        }
        if add_flags & del_flags != 0 {
            return Err(self.src.error("bad inline flags: flag turned on and off", 1));
        }
        Ok(Some((add_flags, del_flags)))
    }
}

fn code_set_item(code: Code) -> SetItem {
    match code {
        Code::Literal(c) => SetItem::Literal(c),
        Code::In(cat) => SetItem::Category(cat),
        // `_class_escape` only returns LITERAL or IN codes.
        Code::At(_) | Code::GroupRef(_) => SetItem::Negate,
    }
}

/// `_uniq`: order-preserving de-duplication.
fn uniq(items: Vec<SetItem>) -> Vec<SetItem> {
    let mut out: Vec<SetItem> = Vec::with_capacity(items.len());
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

/// `_combine_flags`.
pub(crate) fn combine_flags(flags: u32, add: u32, del: u32) -> u32 {
    let base = if add & TYPE_FLAGS != 0 { flags & !TYPE_FLAGS } else { flags };
    (base | add) & !del
}

/// The compile-time checks of `_compiler._compile`, in its traversal order.
pub(crate) fn check_compile(seq: &[Node], flags: u32, groupwidths: &[Option<(u128, u128)>]) -> Result<(), ReError> {
    for node in seq {
        match node {
            Node::Repeat { kind, item, .. } => {
                if flags & fl::TEMPLATE != 0 {
                    return Err(re_error(
                        format!("internal: unsupported template operator {}", kind.opname()),
                        &[],
                        None,
                    ));
                }
                check_compile(item, flags, groupwidths)?;
            }
            Node::Subpattern { add, del, p, .. } => check_compile(p, combine_flags(flags, *add, *del), groupwidths)?,
            Node::Atomic(p) => check_compile(p, flags, groupwidths)?,
            Node::Assert { behind, p, .. } => {
                if *behind {
                    let (lo, hi) = width(p, groupwidths);
                    if lo > MAXCODE {
                        return Err(re_error("looks too much behind", &[], None));
                    }
                    if lo != hi {
                        return Err(re_error("look-behind requires fixed-width pattern", &[], None));
                    }
                }
                check_compile(p, flags, groupwidths)?;
            }
            Node::Branch(items) => {
                for item in items {
                    check_compile(item, flags, groupwidths)?;
                }
            }
            Node::GroupRefExists { yes, no, .. } => {
                check_compile(yes, flags, groupwidths)?;
                if let Some(no) = no {
                    check_compile(no, flags, groupwidths)?;
                }
            }
            Node::Literal(_)
            | Node::NotLiteral(_)
            | Node::Any
            | Node::In(_)
            | Node::At(_)
            | Node::GroupRef(_) => {}
        }
    }
    Ok(())
}

/// A parsed replacement template piece.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    Literal(String),
    Group(usize),
}

/// `_parser.parse_template(source, pattern)`.
pub(crate) fn parse_template(
    source: &str,
    groups: usize,
    groupindex: &IndexMap<String, usize>,
    warnings: &mut Vec<ReWarning>,
) -> Result<Vec<Piece>, ReError> {
    let chars: Vec<char> = source.chars().collect();
    let mut s = Tokenizer::new(&chars)?;
    let mut pieces: Vec<Piece> = Vec::new();
    let mut literal = String::new();
    let addgroup = |s: &Tokenizer<'_>, pieces: &mut Vec<Piece>, literal: &mut String, index: u64, pos: usize| {
        if usize::try_from(index).map_or(true, |i| i > groups) {
            return Err(s.error(format!("invalid group reference {index}"), pos));
        }
        if !literal.is_empty() {
            pieces.push(Piece::Literal(std::mem::take(literal)));
        }
        pieces.push(Piece::Group(usize::try_from(index).unwrap_or(usize::MAX)));
        Ok(())
    };
    while let Some(this) = s.get()? {
        let c = match this {
            Tok::Ch(c) => {
                literal.push(c);
                continue;
            }
            Tok::Esc(c) => c,
        };
        if c == 'g' {
            if !s.match_('<')? {
                return Err(s.error("missing <", 0));
            }
            let name = s.getuntil('>', "group name")?;
            let off = name.chars().count().saturating_add(1);
            let index: u64;
            if isidentifier(&name) {
                s.checkgroupname(&name, 1)?;
                let Some(&i) = groupindex.get(&name) else {
                    return Err(ReError::Index(format!("unknown group name {}", str_repr(&name))));
                };
                index = u64::try_from(i).unwrap_or(u64::MAX);
            } else {
                let value = match PyInt::parse(&name) {
                    Some(v) if !v.is_negative() => v,
                    // CATCH-ALL: ValueError (not an int, or negative).
                    _ => return Err(s.error(format!("bad character in group name {}", str_repr(&name)), off)),
                };
                let i = value.to_u64().unwrap_or(u64::MAX);
                if i >= MAXGROUPS {
                    return Err(s.error(format!("invalid group reference {}", value.text()), off));
                }
                index = i;
                if !(name.chars().all(isdecimal) && name.is_ascii()) {
                    let pos = s.tell().saturating_sub(off);
                    warnings.push(ReWarning {
                        category: "DeprecationWarning",
                        message: format!("bad character in group name {} at position {pos}", str_repr(&name)),
                    });
                }
            }
            addgroup(&s, &mut pieces, &mut literal, index, off)?;
        } else if c == '0' {
            let mut text = String::from("0");
            if s.next.is_some_and(|t| t.is_in(OCTDIGITS)) {
                if let Some(Tok::Ch(d)) = s.get()? {
                    text.push(d);
                }
                if s.next.is_some_and(|t| t.is_in(OCTDIGITS))
                    && let Some(Tok::Ch(d)) = s.get()?
                {
                    text.push(d);
                }
            }
            let v = int_radix(&text, 8).unwrap_or(0) & 0xFF;
            literal.push(char::from_u32(v).unwrap_or('\0'));
        } else if c.is_ascii_digit() {
            let mut text = format!("\\{c}");
            let mut isoctal = false;
            if let Some(Tok::Ch(d)) = s.next
                && d.is_ascii_digit()
            {
                s.advance()?;
                text.push(d);
                if OCTDIGITS.contains(c) && OCTDIGITS.contains(d) && s.next.is_some_and(|t| t.is_in(OCTDIGITS)) {
                    if let Some(Tok::Ch(d2)) = s.get()? {
                        text.push(d2);
                    }
                    isoctal = true;
                    let v = int_radix(text.get(1..).unwrap_or(""), 8).unwrap_or(0);
                    if v > 0o377 {
                        let len = text.chars().count();
                        return Err(s.error(format!("octal escape value {text} outside of range 0-0o377"), len));
                    }
                    literal.push(char::from_u32(v).unwrap_or('\0'));
                }
            }
            if !isoctal {
                let index: u64 = text.get(1..).and_then(|d| d.parse().ok()).unwrap_or(u64::MAX);
                let pos = text.chars().count().saturating_sub(1);
                addgroup(&s, &mut pieces, &mut literal, index, pos)?;
            }
        } else if let Some(v) = simple_escape(c) {
            literal.push(char::from_u32(v).unwrap_or('\0'));
        } else {
            if c.is_ascii_alphabetic() {
                return Err(s.error(format!("bad escape \\{c}"), 2));
            }
            literal.push('\\');
            literal.push(c);
        }
    }
    if !literal.is_empty() {
        pieces.push(Piece::Literal(literal));
    }
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_int_parsing() {
        assert_eq!(PyInt::parse(" 1_0 ").map(|v| v.text()), Some("10".to_owned()));
        assert_eq!(PyInt::parse("-0").map(|v| v.is_negative()), Some(false));
        assert!(PyInt::parse("1__0").is_none());
        assert!(PyInt::parse("_1").is_none());
        assert!(PyInt::parse("").is_none());
        assert_eq!(PyInt::parse("\u{661}\u{662}").map(|v| v.text()), Some("12".to_owned()));
    }

    #[test]
    fn identifiers() {
        assert!(isidentifier("_a1"));
        assert!(isidentifier("\u{e9}t\u{e9}"));
        assert!(!isidentifier("1a"));
        assert!(!isidentifier(""));
        assert!(!isidentifier("a b"));
    }
}
