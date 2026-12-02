// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `re` semantics on top of `fancy-regex` (pitfall P34).
//!
//! Patterns are parsed by a port of `re/_parser.py` (exact `re.error` text, warnings,
//! flags, group bookkeeping) and re-emitted in an engine-neutral `fancy-regex` form:
//! every character class is an explicit code-point set built from the oracle's own
//! tables (`\s \d \w`, IGNORECASE folding incl. `re._casefix`), `\b`/`\B` use CPython's
//! word set, `$` is `AT_END` (`(?=\n?\z)`), `\Z` is `\z`, and so on. Matching follows the
//! `_sre` drivers: `match` is anchored, `fullmatch` must end at the end (with
//! backtracking), and `finditer`/`findall`/`sub`/`split` apply the 3.7+ empty-match rule
//! (after an empty match the next match may not be empty at the same position).
//!
//! Positions reported by [`Match`] are code-point offsets (CPython's), with byte
//! offsets available through [`Match::byte_range`].
//!
//! Not reproduced (see `tests/py_re_cases.rs` ACCEPTED): groups nested deeper than
//! fancy-regex's 64-level parser limit (CPython allows ~300; [`ReError::Unsupported`]);
//! and case-insensitive
//! backreferences compare with the engine's case folding instead of `_sre`'s per-character
//! `lower()` (they differ for e.g. KELVIN SIGN, `İ`, `ς`/`σ`, `ẞ`/`ß`). Approximated:
//! [`Match::lastindex`] is derived from the final group spans and the pattern structure
//! rather than `_sre`'s mark history. A search that exhausts the backtracking budget
//! returns [`ReError::Limit`] where CPython would keep going (callers route it to
//! `RegexLimitError`); counted repeats too large for the delegate NFA (`a{1000000}`) run
//! on the backtracking VM instead.

mod charset;
mod emit;
mod parse;
mod tables;

use std::fmt;
use std::ops::{BitAnd, BitOr, BitOrAssign, Range};
use std::sync::OnceLock;

use indexmap::IndexMap;

use crate::py_warnings::{WarningLocation, warn_default};
use emit::{Boundary, Emitter};
use parse::{Node, Piece};

/// CPython version the generated `py_re` tables come from.
pub const TABLES_PYTHON_VERSION: &str = tables::PYTHON_VERSION;

/// Default backtracking budget per search (`fancy-regex` counts one step per start
/// position plus one per backtrack). CPython has no limit; this one only guards against
/// catastrophic patterns.
pub const DEFAULT_BACKTRACK_LIMIT: usize = 1_000_000_000;

/// `re` flag values (`re.RegexFlag`), with CPython's numeric values.
pub(crate) mod flags {
    pub(crate) const TEMPLATE: u32 = 1;
    pub(crate) const IGNORECASE: u32 = 2;
    pub(crate) const LOCALE: u32 = 4;
    pub(crate) const MULTILINE: u32 = 8;
    pub(crate) const DOTALL: u32 = 16;
    pub(crate) const UNICODE: u32 = 32;
    pub(crate) const VERBOSE: u32 = 64;
    pub(crate) const DEBUG: u32 = 128;
    pub(crate) const ASCII: u32 = 256;
}

/// Python `re` flags (`re.I | re.M`, ...). The numeric values are CPython's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags(u32);

impl Flags {
    pub const NONE: Flags = Flags(0);
    /// `re.T` / `re.TEMPLATE` (deprecated).
    pub const TEMPLATE: Flags = Flags(flags::TEMPLATE);
    /// `re.I` / `re.IGNORECASE`.
    pub const IGNORECASE: Flags = Flags(flags::IGNORECASE);
    /// `re.L` / `re.LOCALE` (a `ValueError` for `str` patterns).
    pub const LOCALE: Flags = Flags(flags::LOCALE);
    /// `re.M` / `re.MULTILINE`.
    pub const MULTILINE: Flags = Flags(flags::MULTILINE);
    /// `re.S` / `re.DOTALL`.
    pub const DOTALL: Flags = Flags(flags::DOTALL);
    /// `re.U` / `re.UNICODE`.
    pub const UNICODE: Flags = Flags(flags::UNICODE);
    /// `re.X` / `re.VERBOSE`.
    pub const VERBOSE: Flags = Flags(flags::VERBOSE);
    /// `re.DEBUG` (not supported: it prints the parse tree).
    pub const DEBUG: Flags = Flags(flags::DEBUG);
    /// `re.A` / `re.ASCII`.
    pub const ASCII: Flags = Flags(flags::ASCII);

    /// Flags from CPython's integer value.
    pub const fn from_bits(bits: u32) -> Flags {
        Flags(bits)
    }

    /// CPython's integer value (`int(flags)`).
    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Flags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Flags {
    type Output = Flags;
    fn bitor(self, rhs: Flags) -> Flags {
        Flags(self.0 | rhs.0)
    }
}

impl BitOrAssign for Flags {
    fn bitor_assign(&mut self, rhs: Flags) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Flags {
    type Output = Flags;
    fn bitand(self, rhs: Flags) -> Flags {
        Flags(self.0 & rhs.0)
    }
}

/// Errors raised by `re` operations.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReError {
    /// `re.error`; `Display` is `str(err)` ("msg at position N", plus
    /// "(line L, column C)" for multi-line patterns).
    #[error("{text}")]
    Error {
        /// `err.msg`
        msg: String,
        /// `err.pos` (code points)
        pos: Option<usize>,
        /// `err.lineno`
        lineno: Option<usize>,
        /// `err.colno`
        colno: Option<usize>,
        /// `str(err)`
        text: String,
    },
    /// `OverflowError` ("the repetition number is too large").
    #[error("{0}")]
    Overflow(String),
    /// `ValueError` (flag combinations).
    #[error("{0}")]
    Value(String),
    /// `IndexError` (unknown group in a template, `no such group`).
    #[error("{0}")]
    Index(String),
    /// The engine's backtracking/stack budget was exhausted; CPython would keep going.
    /// Callers map this to `RegexLimitError`.
    #[error("regex evaluation limit exceeded: {0}")]
    Limit(String),
    /// CPython accepts the pattern but this port cannot reproduce it.
    #[error("unsupported regular expression: {0}")]
    Unsupported(String),
}

impl ReError {
    /// `type(err).__name__` of the CPython exception (`None` for [`ReError::Limit`] and
    /// [`ReError::Unsupported`], which have no CPython counterpart).
    pub fn python_type(&self) -> Option<&'static str> {
        match self {
            ReError::Error { .. } => Some("error"),
            ReError::Overflow(_) => Some("OverflowError"),
            ReError::Value(_) => Some("ValueError"),
            ReError::Index(_) => Some("IndexError"),
            ReError::Limit(_) | ReError::Unsupported(_) => None,
        }
    }
}

/// An `re` failure as the Python exception: `re.error`, or the built-in class.
/// [`ReError::Limit`]/[`ReError::Unsupported`] have no CPython counterpart (CPython would
/// keep matching / accept the pattern): reported as `RuntimeError` (UNVERIFIED
/// divergence). `cpact_utils::regex_guard` reports them as `RegexLimitError` where
/// CPACT catches them (`compile_recipe_regex`, `RegexGuardError::from_match_error`) and
/// uses this function for every other `re` error.
#[must_use]
pub fn re_exception(e: &ReError) -> crate::py_exception::PyException {
    use crate::py_exception::PyException;
    match e.python_type() {
        Some("error") => PyException::new("re", "error", e.to_string()),
        Some(ty) => PyException::builtin(ty, e.to_string()),
        None => PyException::builtin("RuntimeError", e.to_string()),
    }
}

/// A warning CPython's `re` would issue (`warnings.warn`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReWarning {
    /// `FutureWarning` or `DeprecationWarning`.
    pub category: &'static str,
    /// `str(warning.message)`
    pub message: String,
}

fn engine_error(e: &fancy_regex::Error) -> ReError {
    match e {
        fancy_regex::Error::RuntimeError(r) => ReError::Limit(r.to_string()),
        // CATCH-ALL: parse/compile errors of the emitted pattern (size limits etc.).
        _ => ReError::Unsupported(format!("cannot compile for the regex engine: {e}")),
    }
}

/// One compiled form of the pattern (exact or compat `\b`).
struct Engine {
    src: String,
    search: fancy_regex::Regex,
    /// For the must-advance step: `find_not_empty`; `None` when no non-empty match exists.
    nonempty: OnceLock<Result<Option<fancy_regex::Regex>, ReError>>,
    /// `(?:P)\z` for `fullmatch`.
    full: OnceLock<Result<fancy_regex::Regex, ReError>>,
    limit: usize,
}

fn build(src: &str, limit: usize, not_empty: bool) -> Result<fancy_regex::Regex, fancy_regex::Error> {
    let mut b = fancy_regex::RegexBuilder::new(src);
    b.backtrack_limit(limit);
    if not_empty {
        b.find_not_empty(true);
    }
    b.build()
}

type Slots = Vec<Option<(usize, usize)>>;

impl Engine {
    fn new(src: String, limit: usize) -> Result<Engine, ReError> {
        let search = build(&src, limit, false).map_err(|e| engine_error(&e))?;
        Ok(Engine { src, search, nonempty: OnceLock::new(), full: OnceLock::new(), limit })
    }

    fn run(re: &fancy_regex::Regex, input: fancy_regex::RegexInput<'_, str>, n: usize) -> Result<Option<Slots>, ReError> {
        let caps = re.captures_input(input).map_err(|e| engine_error(&e))?;
        Ok(caps.map(|c| (0..=n).map(|i| c.get(i).map(|m| (m.start(), m.end()))).collect()))
    }

    fn search_at(&self, hay: &str, pos: usize, n: usize) -> Result<Option<Slots>, ReError> {
        Self::run(&self.search, fancy_regex::RegexInput::new(hay).from_pos(pos), n)
    }

    fn match_at(&self, hay: &str, pos: usize, n: usize) -> Result<Option<Slots>, ReError> {
        Self::run(&self.search, fancy_regex::RegexInput::new(hay).from_pos(pos).anchored(true), n)
    }

    fn fullmatch(&self, hay: &str, n: usize) -> Result<Option<Slots>, ReError> {
        let full = self.full.get_or_init(|| {
            build(&format!("(?:{})\\z", self.src), self.limit, false).map_err(|e| engine_error(&e))
        });
        match full {
            Ok(re) => Self::run(re, fancy_regex::RegexInput::new(hay).anchored(true), n),
            Err(e) => Err(e.clone()),
        }
    }

    /// `sre_search` with `must_advance`: a non-empty match at `pos`, else a normal
    /// search from the next character.
    fn search_advancing(&self, hay: &str, pos: usize, n: usize) -> Result<Option<Slots>, ReError> {
        let nonempty = self.nonempty.get_or_init(|| match build(&self.src, self.limit, true) {
            Ok(re) => Ok(Some(re)),
            Err(fancy_regex::Error::CompileError(c))
                if matches!(*c, fancy_regex::CompileError::PatternCanNeverMatch) =>
            {
                Ok(None)
            }
            Err(e) => Err(engine_error(&e)),
        });
        match nonempty {
            Ok(Some(re)) => {
                if let Some(slots) = Self::run(re, fancy_regex::RegexInput::new(hay).from_pos(pos).anchored(true), n)? {
                    return Ok(Some(slots));
                }
            }
            Ok(None) => {}
            Err(e) => return Err(e.clone()),
        }
        match next_char(hay, pos) {
            Some(next) => self.search_at(hay, next, n),
            None => Ok(None),
        }
    }
}

/// Byte offset of the character after the one at `pos`, `None` at the end.
fn next_char(hay: &str, pos: usize) -> Option<usize> {
    let c = hay.get(pos..)?.chars().next()?;
    pos.checked_add(c.len_utf8())
}

/// Per-group facts used to derive `lastindex`.
#[derive(Clone, Debug, Default)]
struct GroupMeta {
    /// Order of the group's closing parenthesis.
    close_rank: usize,
    /// Enclosing repeats, outermost first.
    loops: Vec<usize>,
}

fn collect_meta(seq: &[Node], stack: &mut Vec<usize>, next_loop: &mut usize, rank: &mut usize, out: &mut [GroupMeta]) {
    for node in seq {
        match node {
            Node::Subpattern { group, p, .. } => {
                collect_meta(p, stack, next_loop, rank, out);
                if let Some(meta) = group.and_then(|g| out.get_mut(g)) {
                    meta.close_rank = *rank;
                    meta.loops.clone_from(stack);
                    *rank = rank.saturating_add(1);
                }
            }
            Node::Repeat { item, .. } => {
                stack.push(*next_loop);
                *next_loop = next_loop.saturating_add(1);
                collect_meta(item, stack, next_loop, rank, out);
                stack.pop();
            }
            Node::Branch(items) => {
                for item in items {
                    collect_meta(item, stack, next_loop, rank, out);
                }
            }
            Node::Atomic(p) | Node::Assert { p, .. } => collect_meta(p, stack, next_loop, rank, out),
            Node::GroupRefExists { yes, no, .. } => {
                collect_meta(yes, stack, next_loop, rank, out);
                if let Some(no) = no {
                    collect_meta(no, stack, next_loop, rank, out);
                }
            }
            Node::Literal(_) | Node::NotLiteral(_) | Node::Any | Node::In(_) | Node::At(_) | Node::GroupRef(_) => {}
        }
    }
}

/// A compiled pattern (`re.Pattern`).
pub struct Regex {
    pattern: String,
    flags: Flags,
    groups: usize,
    groupindex: IndexMap<String, usize>,
    names: Vec<Option<String>>,
    meta: Vec<GroupMeta>,
    warnings: Vec<ReWarning>,
    full: Engine,
    /// Source of the variant using the engine's `\b`, when the pattern has `\b`/`\B`.
    compat_src: Option<String>,
    compat_needs_ascii: bool,
    compat: OnceLock<Option<Engine>>,
    limit: usize,
}

impl fmt::Debug for Regex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Regex").field("pattern", &self.pattern).field("flags", &self.flags).finish_non_exhaustive()
    }
}

impl Regex {
    /// `re.compile(pattern, flags)`.
    pub fn new(pattern: &str, flags: Flags) -> Result<Regex, ReError> {
        Self::with_backtrack_limit(pattern, flags, DEFAULT_BACKTRACK_LIMIT)
    }

    /// `re.compile` with a custom backtracking budget (see [`DEFAULT_BACKTRACK_LIMIT`]).
    pub fn with_backtrack_limit(pattern: &str, flags: Flags, limit: usize) -> Result<Regex, ReError> {
        Self::compile_with_warnings(pattern, flags, limit).0
    }

    /// `re.compile`, also returning the warnings CPython issues while compiling, even
    /// when compilation fails.
    pub fn compile_with_warnings(
        pattern: &str,
        flags: Flags,
        limit: usize,
    ) -> (Result<Regex, ReError>, Vec<ReWarning>) {
        let mut warnings = Vec::new();
        let result = Self::compile_inner(pattern, flags, limit, &mut warnings);
        let result = result.map(|mut re| {
            re.warnings.clone_from(&warnings);
            re
        });
        (result, warnings)
    }

    fn compile_inner(pattern: &str, flags: Flags, limit: usize, warnings: &mut Vec<ReWarning>) -> Result<Regex, ReError> {
        // Python reference: Lib/re/__init__.py `_compile`
        if flags.0 & flags::TEMPLATE != 0 {
            warnings.push(ReWarning {
                category: "DeprecationWarning",
                message: "The re.TEMPLATE/re.T flag is deprecated as it is an undocumented flag without an \
                          obvious purpose. Don't use it."
                    .to_owned(),
            });
        }
        if flags.0 & flags::DEBUG != 0 {
            return Err(ReError::Unsupported("re.DEBUG is not supported".to_owned()));
        }
        let chars: Vec<char> = pattern.chars().collect();
        let parsed = parse::parse(&chars, flags.0, warnings)?;
        let all_flags = flags.0 | parsed.state.flags;
        let widths = &parsed.state.groupwidths;
        parse::check_compile(&parsed.seq, all_flags, widths)?;
        let emit_with = |boundary: Boundary, threshold: u64| {
            let mut em = Emitter::new(boundary, widths, threshold);
            em.seq(&parsed.seq, all_flags);
            em.finish()
        };
        // If the delegate NFA is still too large, retry with every counted repeat on the
        // VM (same matches, slower).
        let mut threshold = emit::LARGE_REPEAT;
        let (src, info) = emit_with(Boundary::Exact, threshold);
        let full = match Engine::new(src, limit) {
            Ok(e) => e,
            Err(ReError::Unsupported(_)) => {
                threshold = 1;
                Engine::new(emit_with(Boundary::Exact, threshold).0, limit)?
            }
            Err(e) => return Err(e),
        };
        let compat_src = if info.unicode_boundary || info.ascii_boundary {
            Some(emit_with(Boundary::Engine, threshold).0)
        } else {
            None
        };
        let n = parsed.state.groups().saturating_sub(1);
        let mut names = vec![None; n.saturating_add(1)];
        for (name, &g) in &parsed.state.groupdict {
            if let Some(slot) = names.get_mut(g) {
                *slot = Some(name.clone());
            }
        }
        let mut meta = vec![GroupMeta::default(); n.saturating_add(1)];
        collect_meta(&parsed.seq, &mut Vec::new(), &mut 0, &mut 0, &mut meta);
        Ok(Regex {
            pattern: pattern.to_owned(),
            flags: Flags(all_flags),
            groups: n,
            groupindex: parsed.state.groupdict,
            names,
            meta,
            warnings: Vec::new(),
            full,
            compat_src,
            compat_needs_ascii: info.ascii_boundary,
            compat: OnceLock::new(),
            limit,
        })
    }

    /// `Pattern.pattern`
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// `Pattern.flags` (includes `re.UNICODE` unless `re.ASCII`, and inline flags).
    pub fn flags(&self) -> Flags {
        self.flags
    }

    /// `Pattern.groups`
    pub fn groups(&self) -> usize {
        self.groups
    }

    /// `Pattern.groupindex` (definition order).
    pub fn groupindex(&self) -> &IndexMap<String, usize> {
        &self.groupindex
    }

    /// Warnings issued while compiling (`FutureWarning`/`DeprecationWarning`).
    pub fn warnings(&self) -> &[ReWarning] {
        &self.warnings
    }

    /// The `fancy-regex` pattern used for matching (diagnostics).
    pub fn engine_pattern(&self) -> &str {
        &self.full.src
    }

    fn engine_for(&self, hay: &str) -> &Engine {
        if let Some(src) = &self.compat_src
            && self.compat_ok(hay)
            && let Some(e) = self.compat.get_or_init(|| Engine::new(src.clone(), self.limit).ok())
        {
            return e;
        }
        &self.full
    }

    /// Whether the engine's `\b` agrees with CPython's on every position of `hay`.
    fn compat_ok(&self, hay: &str) -> bool {
        if hay.is_empty() {
            // `\B` never matches an empty string in CPython.
            return false;
        }
        if hay.is_ascii() {
            return true;
        }
        if self.compat_needs_ascii {
            return false;
        }
        hay.chars().filter(|c| !c.is_ascii()).all(word_sets_agree)
    }

    fn new_match<'r, 't>(&'r self, hay: &'t str, slots: Slots, cursor: &mut (usize, usize)) -> Match<'r, 't> {
        let start = slots.first().copied().flatten().map_or(0, |(s, _)| s);
        let start_cp = if hay.is_ascii() {
            start
        } else if start >= cursor.0 {
            cursor.1.saturating_add(hay.get(cursor.0..start).map_or(0, |s| s.chars().count()))
        } else {
            hay.get(..start).map_or(0, |s| s.chars().count())
        };
        *cursor = (start, start_cp);
        Match { re: self, hay, slots, base: (start, start_cp), ascii: hay.is_ascii() }
    }

    /// `Pattern.search(string)`.
    pub fn search<'r, 't>(&'r self, string: &'t str) -> Result<Option<Match<'r, 't>>, ReError> {
        let slots = self.engine_for(string).search_at(string, 0, self.groups)?;
        Ok(slots.map(|s| self.new_match(string, s, &mut (0, 0))))
    }

    /// `Pattern.match(string)` (anchored at the start).
    pub fn match_<'r, 't>(&'r self, string: &'t str) -> Result<Option<Match<'r, 't>>, ReError> {
        let slots = self.engine_for(string).match_at(string, 0, self.groups)?;
        Ok(slots.map(|s| self.new_match(string, s, &mut (0, 0))))
    }

    /// `Pattern.fullmatch(string)`.
    pub fn fullmatch<'r, 't>(&'r self, string: &'t str) -> Result<Option<Match<'r, 't>>, ReError> {
        let slots = self.engine_for(string).fullmatch(string, self.groups)?;
        Ok(slots.map(|s| self.new_match(string, s, &mut (0, 0))))
    }

    /// `Pattern.finditer(string)`.
    pub fn finditer<'r, 't>(&'r self, string: &'t str) -> FindIter<'r, 't> {
        FindIter {
            scanner: Scanner { re: self, eng: self.engine_for(string), hay: string, pos: 0, must_advance: false, done: false },
            cursor: (0, 0),
        }
    }

    /// `Pattern.findall(string)`: whole matches, group 1, or tuples of all groups
    /// (unmatched groups are `""`).
    pub fn findall<'t>(&self, string: &'t str) -> Result<Vec<FindAllItem<'t>>, ReError> {
        let mut out = Vec::new();
        let mut scanner = self.scanner(string);
        while let Some(slots) = scanner.next_slots()? {
            let text = |g: usize| slots.get(g).copied().flatten().and_then(|(s, e)| string.get(s..e)).unwrap_or("");
            out.push(match self.groups {
                0 => FindAllItem::Str(text(0)),
                1 => FindAllItem::Str(text(1)),
                n => FindAllItem::Tuple((1..=n).map(text).collect()),
            });
        }
        Ok(out)
    }

    fn scanner<'r, 't>(&'r self, hay: &'t str) -> Scanner<'r, 't> {
        Scanner { re: self, eng: self.engine_for(hay), hay, pos: 0, must_advance: false, done: false }
    }

    /// `Pattern.split(string, maxsplit)`; `None` for groups that did not participate.
    pub fn split<'t>(&self, string: &'t str, maxsplit: i64) -> Result<Vec<Option<&'t str>>, ReError> {
        let mut out = Vec::new();
        let mut scanner = self.scanner(string);
        let mut last = 0;
        let mut n: i64 = 0;
        while maxsplit == 0 || n < maxsplit {
            let Some(slots) = scanner.next_slots()? else { break };
            let (b, e) = slots.first().copied().flatten().unwrap_or((last, last));
            out.push(Some(string.get(last..b).unwrap_or("")));
            for g in 1..=self.groups {
                out.push(slots.get(g).copied().flatten().and_then(|(s, e)| string.get(s..e)));
            }
            n = n.saturating_add(1);
            last = e;
        }
        out.push(Some(string.get(last..).unwrap_or("")));
        Ok(out)
    }

    /// Parses a replacement template (`re._parser.parse_template`), with the warnings
    /// CPython issues for it.
    pub fn parse_template(&self, template: &str) -> Result<(Template, Vec<ReWarning>), ReError> {
        let mut warnings = Vec::new();
        let pieces = parse::parse_template(template, self.groups, &self.groupindex, &mut warnings)?;
        Ok((Template { pieces }, warnings))
    }

    /// `Pattern.sub(repl, string, count)` with a template `repl`.
    pub fn sub(&self, repl: &str, string: &str, count: i64) -> Result<String, ReError> {
        self.subn(repl, string, count).map(|(s, _)| s)
    }

    /// `Pattern.subn(repl, string, count)` with a template `repl`.
    pub fn subn(&self, repl: &str, string: &str, count: i64) -> Result<(String, usize), ReError> {
        // Python reference: Modules/_sre/sre.c pattern_subx (no backslash: literal).
        let template = if repl.contains('\\') {
            self.parse_template(repl)?.0
        } else {
            Template { pieces: vec![Piece::Literal(repl.to_owned())] }
        };
        self.try_subn_with(string, count, |m| Ok::<_, ReError>(template.expand(m)))
    }

    /// `Pattern.sub(func, string, count)`.
    pub fn sub_with<F: FnMut(&Match<'_, '_>) -> String>(&self, string: &str, count: i64, mut f: F) -> Result<String, ReError> {
        self.try_subn_with(string, count, |m| Ok::<_, ReError>(f(m))).map(|(s, _)| s)
    }

    /// `Pattern.subn(func, string, count)` with a fallible `func` (its error stops the
    /// substitution, like an exception raised by the Python callable).
    pub fn try_subn_with<E, F>(&self, string: &str, count: i64, mut f: F) -> Result<(String, usize), E>
    where
        E: From<ReError>,
        F: FnMut(&Match<'_, '_>) -> Result<String, E>,
    {
        let mut out = String::with_capacity(string.len());
        let mut scanner = self.scanner(string);
        let mut cursor = (0, 0);
        let mut last = 0;
        let mut n: usize = 0;
        while count == 0 || i64::try_from(n).is_ok_and(|n| n < count) {
            let Some(slots) = scanner.next_slots()? else { break };
            let m = self.new_match(string, slots, &mut cursor);
            let (b, e) = m.byte_range(0).map_or((last, last), |r| (r.start, r.end));
            out.push_str(string.get(last..b).unwrap_or(""));
            out.push_str(&f(&m)?);
            n = n.saturating_add(1);
            last = e;
        }
        out.push_str(string.get(last..).unwrap_or(""));
        Ok((out, n))
    }
}

/// Whether CPython's `\w` and the engine's `\w` agree on `c`.
fn word_sets_agree(c: char) -> bool {
    static ENGINE_WORD: OnceLock<Option<regex::Regex>> = OnceLock::new();
    let py = charset::range_contains(crate::unicode_tables::RE_WORD, u32::from(c));
    let engine = ENGINE_WORD.get_or_init(|| regex::Regex::new(r"\A\w\z").ok());
    let mut buf = [0u8; 4];
    engine.as_ref().is_some_and(|re| re.is_match(c.encode_utf8(&mut buf)) == py)
}

/// The `_sre` search loop shared by `finditer`, `findall`, `sub` and `split`.
struct Scanner<'r, 't> {
    re: &'r Regex,
    eng: &'r Engine,
    hay: &'t str,
    pos: usize,
    must_advance: bool,
    done: bool,
}

impl Scanner<'_, '_> {
    fn next_slots(&mut self) -> Result<Option<Slots>, ReError> {
        if self.done || self.pos > self.hay.len() {
            return Ok(None);
        }
        let n = self.re.groups;
        let found = if self.must_advance {
            self.eng.search_advancing(self.hay, self.pos, n)
        } else {
            self.eng.search_at(self.hay, self.pos, n)
        };
        match found {
            Ok(Some(slots)) => {
                let (s, e) = slots.first().copied().flatten().unwrap_or((self.pos, self.pos));
                self.must_advance = s == e;
                self.pos = e;
                Ok(Some(slots))
            }
            Ok(None) => {
                self.done = true;
                Ok(None)
            }
            Err(err) => {
                self.done = true;
                Err(err)
            }
        }
    }
}

/// Iterator returned by [`Regex::finditer`].
pub struct FindIter<'r, 't> {
    scanner: Scanner<'r, 't>,
    cursor: (usize, usize),
}

impl<'r, 't> Iterator for FindIter<'r, 't> {
    type Item = Result<Match<'r, 't>, ReError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.scanner.next_slots() {
            Ok(Some(slots)) => Some(Ok(self.scanner.re.new_match(self.scanner.hay, slots, &mut self.cursor))),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

/// An item of [`Regex::findall`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindAllItem<'t> {
    /// A `str` (no groups: the match; one group: that group).
    Str(&'t str),
    /// A tuple of all groups (several groups).
    Tuple(Vec<&'t str>),
}

impl FindAllItem<'_> {
    /// The Python value (`str` or `tuple` of `str`).
    pub fn to_py_value(&self) -> crate::PyValue {
        match self {
            FindAllItem::Str(s) => crate::PyValue::Str((*s).to_owned()),
            FindAllItem::Tuple(v) => crate::PyValue::Tuple(v.iter().map(|s| crate::PyValue::Str((*s).to_owned())).collect()),
        }
    }
}

/// A parsed `sub()` replacement template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    pieces: Vec<Piece>,
}

impl Template {
    /// `_parser.expand_template`: unmatched groups expand to `""`.
    pub fn expand(&self, m: &Match<'_, '_>) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Literal(s) => out.push_str(s),
                Piece::Group(g) => out.push_str(m.group(*g).unwrap_or("")),
            }
        }
        out
    }
}

/// A match (`re.Match`). Positions are code points unless named `byte_*`.
#[derive(Clone)]
pub struct Match<'r, 't> {
    re: &'r Regex,
    hay: &'t str,
    slots: Slots,
    /// (byte, code point) of the match start.
    base: (usize, usize),
    ascii: bool,
}

impl fmt::Debug for Match<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Match").field("span", &self.span()).field("match", &self.as_str()).finish()
    }
}

impl<'r, 't> Match<'r, 't> {
    fn cp(&self, byte: usize) -> usize {
        if self.ascii {
            return byte;
        }
        let (b0, c0) = self.base;
        if byte >= b0 {
            c0.saturating_add(self.hay.get(b0..byte).map_or(0, |s| s.chars().count()))
        } else {
            c0.saturating_sub(self.hay.get(byte..b0).map_or(0, |s| s.chars().count()))
        }
    }

    /// The pattern that produced this match (`Match.re`).
    pub fn re(&self) -> &'r Regex {
        self.re
    }

    /// The searched string (`Match.string`).
    pub fn string(&self) -> &'t str {
        self.hay
    }

    /// `Match.group(0)`.
    pub fn as_str(&self) -> &'t str {
        self.group(0).unwrap_or("")
    }

    /// `Match.group(g)`; `None` when the group did not participate or does not exist.
    pub fn group(&self, g: usize) -> Option<&'t str> {
        let (s, e) = self.slots.get(g).copied().flatten()?;
        self.hay.get(s..e)
    }

    /// `Match.group(g)` with CPython's `IndexError("no such group")`.
    pub fn group_checked(&self, g: usize) -> Result<Option<&'t str>, ReError> {
        if g > self.re.groups {
            return Err(ReError::Index("no such group".to_owned()));
        }
        Ok(self.group(g))
    }

    /// `Match.group(name)`, with `IndexError("no such group")` for unknown names.
    pub fn name(&self, name: &str) -> Result<Option<&'t str>, ReError> {
        match self.re.groupindex.get(name) {
            Some(&g) => Ok(self.group(g)),
            None => Err(ReError::Index("no such group".to_owned())),
        }
    }

    /// `Match.groups()` (default `None`).
    pub fn groups(&self) -> Vec<Option<&'t str>> {
        (1..=self.re.groups).map(|g| self.group(g)).collect()
    }

    /// `Match.groupdict()` (definition order).
    pub fn groupdict(&self) -> IndexMap<&'r str, Option<&'t str>> {
        self.re.groupindex.iter().map(|(k, &g)| (k.as_str(), self.group(g))).collect()
    }

    /// `Match.start()` (code points).
    pub fn start(&self) -> usize {
        self.span().0
    }

    /// `Match.end()` (code points).
    pub fn end(&self) -> usize {
        self.span().1
    }

    /// `Match.span()` (code points).
    pub fn span(&self) -> (usize, usize) {
        self.group_span(0).unwrap_or((0, 0))
    }

    /// `Match.span(g)` in code points; `None` where CPython returns `(-1, -1)` (or for a
    /// group that does not exist).
    pub fn group_span(&self, g: usize) -> Option<(usize, usize)> {
        let (s, e) = self.slots.get(g).copied().flatten()?;
        Some((self.cp(s), self.cp(e)))
    }

    /// Byte range of group `g` in [`Match::string`].
    pub fn byte_range(&self, g: usize) -> Option<Range<usize>> {
        let (s, e) = self.slots.get(g).copied().flatten()?;
        Some(s..e)
    }

    /// `Match.lastindex`: the matched group whose `)` was passed last.
    pub fn lastindex(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for g in 1..=self.re.groups {
            let Some((_, end)) = self.slots.get(g).copied().flatten() else { continue };
            best = match best {
                None => Some(g),
                Some(b) => {
                    let b_end = self.slots.get(b).copied().flatten().map_or(0, |(_, e)| e);
                    let (gm, bm) = (self.re.meta.get(g), self.re.meta.get(b));
                    let shared_loop = match (gm, bm) {
                        (Some(x), Some(y)) => !x.loops.is_empty() && x.loops.first() == y.loops.first(),
                        // CATCH-ALL: metadata always exists for every group.
                        _ => false,
                    };
                    let later = if shared_loop && end != b_end {
                        end > b_end
                    } else {
                        gm.map_or(0, |m| m.close_rank) > bm.map_or(0, |m| m.close_rank)
                    };
                    Some(if later { g } else { b })
                }
            };
        }
        best
    }

    /// `Match.lastgroup`.
    pub fn lastgroup(&self) -> Option<&'r str> {
        let g = self.lastindex()?;
        self.re.names.get(g).and_then(|n| n.as_deref())
    }

    /// `Match.expand(template)`.
    pub fn expand(&self, template: &str) -> Result<String, ReError> {
        Ok(self.re.parse_template(template)?.0.expand(self))
    }
}

/// `re.compile(pattern, flags)`.
pub fn compile(pattern: &str, flags: Flags) -> Result<Regex, ReError> {
    Regex::new(pattern, flags)
}

/// `re._MAXCACHE`.
const MAXCACHE: usize = 512;

/// The keys of `re._cache` (CPython 3.11: `(type(pattern), pattern, flags)`, filled on a
/// successful compile, the oldest entry dropped first when it holds `_MAXCACHE`).
static RE_CACHE: std::sync::Mutex<Option<indexmap::IndexSet<(String, u32)>>> = std::sync::Mutex::new(None);

/// `re.compile(pattern, flags)` — or any `re` module function given a pattern string
/// (`re.search`/`match`/`fullmatch`/`sub`/`split`/`findall`/`finditer` all go through
/// `re._compile`) — called from the Python line `at`, issuing CPython's compile-time
/// warnings the way the default warning filters show them:
///
/// * `re._compile` checks its cache first: a pattern (with these flags) already compiled
///   successfully by an earlier `compile_at` call issues no warnings again, whatever the
///   location (the cache keeps the 512 most recently *inserted* patterns, as 3.11);
/// * otherwise each `FutureWarning` of the parser ("Possible nested set at position 1",
///   set operations) is attributed to `at` (`stacklevel` points at the caller of the `re`
///   function) and printed once per (message, location) by [`warn_default`];
/// * a `DeprecationWarning` (`re.TEMPLATE`) is ignored: the default filters only show it
///   in `__main__`, and no CPACT module runs as `__main__`;
/// * the warnings are issued even when compiling then fails (`re.error`).
///
/// Use it for every pattern that comes from data (recipes, map files, configs); a
/// literal pattern of the Python source never warns.
///
/// # Errors
/// What [`Regex::new`] returns.
pub fn compile_at(pattern: &str, flags: Flags, at: &WarningLocation<'_>) -> Result<Regex, ReError> {
    compile_at_with_limit(pattern, flags, DEFAULT_BACKTRACK_LIMIT, at)
}

/// [`compile_at`] with a custom backtracking budget ([`Regex::with_backtrack_limit`]).
///
/// # Errors
/// What [`Regex::with_backtrack_limit`] returns.
pub fn compile_at_with_limit(
    pattern: &str,
    flags: Flags,
    limit: usize,
    at: &WarningLocation<'_>,
) -> Result<Regex, ReError> {
    let key = (pattern.to_owned(), flags.0);
    let cached = {
        let guard = RE_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().is_some_and(|c| c.contains(&key))
    };
    let (result, warnings) = Regex::compile_with_warnings(pattern, flags, limit);
    if cached {
        return result;
    }
    emit_warnings(&warnings, at);
    if result.is_ok() {
        let mut guard = RE_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cache = guard.get_or_insert_with(indexmap::IndexSet::new);
        if !cache.contains(&key) {
            if cache.len() >= MAXCACHE {
                // Drop the oldest item
                cache.shift_remove_index(0);
            }
            cache.insert(key);
        }
    }
    result
}

/// Issues `re` compile warnings attributed to `at` under the default filters (see
/// [`compile_at`]); for call sites that compile with [`Regex::compile_with_warnings`]
/// themselves. Returns how many were printed.
pub fn emit_warnings(warnings: &[ReWarning], at: &WarningLocation<'_>) -> usize {
    warnings
        .iter()
        .filter(|w| w.category != "DeprecationWarning")
        .filter(|w| warn_default(w.category, &w.message, at))
        .count()
}

/// `re.sub(pattern, repl, string, count, flags)`.
pub fn sub(pattern: &str, repl: &str, string: &str, count: i64, flags: Flags) -> Result<String, ReError> {
    Regex::new(pattern, flags)?.sub(repl, string, count)
}

/// `re.split(pattern, string, maxsplit, flags)`.
pub fn split<'t>(pattern: &str, string: &'t str, maxsplit: i64, flags: Flags) -> Result<Vec<Option<&'t str>>, ReError> {
    Regex::new(pattern, flags)?.split(string, maxsplit)
}

/// `re.findall(pattern, string, flags)`.
pub fn findall<'t>(pattern: &str, string: &'t str, flags: Flags) -> Result<Vec<FindAllItem<'t>>, ReError> {
    Regex::new(pattern, flags)?.findall(string)
}

/// `re.escape(pattern)`: backslash before `()[]{}?*+-|^$\.&~#`, space and `\t\n\r\v\f`.
pub fn escape(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_come_from_the_same_oracle() {
        assert_eq!(TABLES_PYTHON_VERSION, crate::ORACLE_PYTHON);
    }

    #[test]
    fn smoke() {
        let re = Regex::new(r"(?P<w>\w+)\s*$", Flags::NONE).unwrap();
        let m = re.search("h\u{e9}llo  \n").unwrap().unwrap();
        assert_eq!(m.span(), (0, 8));
        assert_eq!(m.name("w").unwrap(), Some("h\u{e9}llo"));
        assert_eq!(re.sub("<\\g<w>>", "ab cd", 0).unwrap(), "ab <cd>");
        assert_eq!(Regex::new("x*", Flags::NONE).unwrap().sub("-", "abxd", 0).unwrap(), "-a-b--d-");
    }
}
