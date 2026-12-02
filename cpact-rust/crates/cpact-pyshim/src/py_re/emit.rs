// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! AST → `fancy-regex` pattern text.
//!
//! The emitted pattern never relies on the engine's flags, case folding or Unicode
//! classes: every character class is an explicit code-point set computed by
//! `charset.rs` (CPython's tables and IGNORECASE rules), `.`/`^`/`$` are written in
//! their explicit forms, and `\b`/`\B` are lookarounds over CPython's `\w` table (or
//! the engine's `\b` in the "compat" variant, used only for haystacks on which both
//! word definitions agree).

use std::fmt::Write as _;

use super::charset::{CaseMode, CharSet, in_set, literal_set, word_set};
use super::flags as fl;
use super::parse::{At, Node, RepeatKind, combine_flags, width};
use super::tables::MAXREPEAT;

/// Which `\b`/`\B` form to emit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Boundary {
    /// Lookarounds over CPython's word set (always exact).
    Exact,
    /// The engine's `\b`/`\B` (exact only on haystacks where the word sets agree).
    Engine,
}

/// What the emitter saw, for choosing engine variants.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EmitInfo {
    /// A `\b`/`\B` under Unicode word rules.
    pub(crate) unicode_boundary: bool,
    /// A `\b`/`\B` under ASCII word rules.
    pub(crate) ascii_boundary: bool,
}

pub(crate) struct Emitter<'a> {
    out: String,
    boundary: Boundary,
    groupwidths: &'a [Option<(u128, u128)>],
    /// Counted repeats above this count are forced onto the backtracking VM (which
    /// keeps a counter) instead of being unrolled into the delegate NFA.
    hard_threshold: u64,
    pub(crate) info: EmitInfo,
}

/// A class that matches nothing.
const NEVER: &str = r"[^\x{0}-\x{10FFFF}]";

/// Default `hard_threshold`: `\w{100}` still fits the delegate NFA size limit.
pub(crate) const LARGE_REPEAT: u64 = 100;

impl<'a> Emitter<'a> {
    pub(crate) fn new(boundary: Boundary, groupwidths: &'a [Option<(u128, u128)>], hard_threshold: u64) -> Self {
        Emitter { out: String::new(), boundary, groupwidths, hard_threshold, info: EmitInfo::default() }
    }

    pub(crate) fn finish(self) -> (String, EmitInfo) {
        (self.out, self.info)
    }

    pub(crate) fn seq(&mut self, nodes: &[Node], flags: u32) {
        for n in nodes {
            self.node(n, flags);
        }
    }

    fn mode(flags: u32) -> CaseMode {
        CaseMode { ignore: flags & fl::IGNORECASE != 0, unicode: flags & fl::UNICODE != 0 }
    }

    fn push_char(&mut self, c: u32) {
        match char::from_u32(c) {
            Some(ch) if ch.is_ascii_alphanumeric() || ch == '_' => self.out.push(ch),
            Some(_) => {
                let _ = write!(self.out, "\\x{{{c:X}}}");
            }
            // A surrogate code point never occurs in a Rust `str`.
            None => self.out.push_str(NEVER),
        }
    }

    fn push_set(&mut self, set: &CharSet) {
        let set = set.without_surrogates();
        if set.is_empty() {
            self.out.push_str(NEVER);
            return;
        }
        if let Some(c) = set.as_single() {
            self.push_char(c);
            return;
        }
        self.out.push('[');
        for &(lo, hi) in set.ranges() {
            if lo == hi {
                let _ = write!(self.out, "\\x{{{lo:X}}}");
            } else {
                let _ = write!(self.out, "\\x{{{lo:X}}}-\\x{{{hi:X}}}");
            }
        }
        self.out.push(']');
    }

    fn sub(&mut self, nodes: &[Node], flags: u32) -> String {
        let saved = std::mem::take(&mut self.out);
        self.seq(nodes, flags);
        std::mem::replace(&mut self.out, saved)
    }

    fn node(&mut self, node: &Node, flags: u32) {
        match node {
            Node::Literal(c) => {
                let set = literal_set(*c, Self::mode(flags));
                match set.as_single() {
                    Some(only) if only == *c => self.push_char(*c),
                    // CATCH-ALL: case-insensitive literal with several members.
                    _ => self.push_set(&set),
                }
            }
            Node::NotLiteral(c) => {
                let set = literal_set(*c, Self::mode(flags)).complement();
                self.push_set(&set);
            }
            Node::Any => {
                if flags & fl::DOTALL != 0 {
                    self.out.push_str("(?s:.)");
                } else {
                    self.out.push_str("[^\\n]");
                }
            }
            Node::In(items) => {
                let set = in_set(items, Self::mode(flags));
                self.push_set(&set);
            }
            Node::At(at) => self.at(*at, flags),
            Node::Branch(items) => {
                self.out.push_str("(?:");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push('|');
                    }
                    self.seq(item, flags);
                }
                self.out.push(')');
            }
            Node::Repeat { kind, min, max, item } => self.repeat(*kind, *min, *max, item, flags),
            Node::Subpattern { group, add, del, p } => {
                let inner = combine_flags(flags, *add, *del);
                self.out.push_str(if group.is_some() { "(" } else { "(?:" });
                self.seq(p, inner);
                self.out.push(')');
            }
            Node::Atomic(p) => {
                self.out.push_str("(?>");
                self.seq(p, flags);
                self.out.push(')');
            }
            Node::Assert { behind, negate, p } => {
                self.out.push_str(match (behind, negate) {
                    (false, false) => "(?=",
                    (false, true) => "(?!",
                    (true, false) => "(?<=",
                    (true, true) => "(?<!",
                });
                self.seq(p, flags);
                self.out.push(')');
            }
            Node::GroupRef(g) => {
                if flags & fl::IGNORECASE != 0 {
                    let _ = write!(self.out, "(?i:\\k<{g}>)");
                } else {
                    let _ = write!(self.out, "\\k<{g}>");
                }
            }
            Node::GroupRefExists { group, yes, no } => {
                let yes_s = self.sub(yes, flags);
                let no_s = no.as_ref().map(|n| self.sub(n, flags)).unwrap_or_default();
                if yes_s.is_empty() && no_s.is_empty() {
                    // `(?(n)|)` always matches the empty string.
                    return;
                }
                let _ = write!(self.out, "(?({group})");
                if !yes_s.is_empty() {
                    let _ = write!(self.out, "(?:{yes_s})");
                }
                // Always an explicit `|`: without it fancy-regex fails when the group is unset.
                self.out.push('|');
                if !no_s.is_empty() {
                    let _ = write!(self.out, "(?:{no_s})");
                }
                self.out.push(')');
            }
        }
    }

    fn at(&mut self, at: At, flags: u32) {
        let multiline = flags & fl::MULTILINE != 0;
        match at {
            At::Beginning if multiline => self.out.push_str("(?m:^)"),
            At::Beginning | At::BeginningString => self.out.push_str("\\A"),
            At::End if multiline => self.out.push_str("(?m:$)"),
            // AT_END: at the end, or before a final newline.
            At::End => self.out.push_str("(?=\\n?\\z)"),
            At::EndString => self.out.push_str("\\z"),
            At::Boundary | At::NonBoundary => {
                let unicode = flags & fl::UNICODE != 0;
                if unicode {
                    self.info.unicode_boundary = true;
                } else {
                    self.info.ascii_boundary = true;
                }
                let non = at == At::NonBoundary;
                if self.boundary == Boundary::Engine {
                    self.out.push_str(if non { "\\B" } else { "\\b" });
                    return;
                }
                let mut w = Emitter::new(self.boundary, self.groupwidths, self.hard_threshold);
                w.push_set(&word_set(unicode));
                let w = w.out;
                if non {
                    // AT_NON_BOUNDARY is false on an empty string.
                    let _ = write!(self.out, "(?:(?!\\A\\z)(?:(?<={w})(?={w})|(?<!{w})(?!{w})))");
                } else {
                    let _ = write!(self.out, "(?:(?<={w})(?!{w})|(?<!{w})(?={w}))");
                }
            }
        }
    }

    fn repeat(&mut self, kind: RepeatKind, min: u64, max: u64, item: &[Node], flags: u32) {
        let body = self.sub(item, flags);
        let (lo, hi) = width(item, self.groupwidths);
        if max == 0 {
            // Zero iterations: matches the empty string and the groups stay unset. Groups
            // inside are still emitted (behind a branch that never matches) so that the
            // numbering of later groups is unchanged.
            if has_capture(item) {
                let _ = write!(self.out, "(?:{NEVER}(?:{body})|)");
            }
            return;
        }
        let lazy = kind == RepeatKind::Min;
        let open = if kind == RepeatKind::Possessive { "(?>" } else { "" };
        let close = if kind == RepeatKind::Possessive { ")" } else { "" };
        if hi == 0 {
            // A zero-width body (e.g. a lookaround) is tried at most once: CPython stops
            // iterating when an iteration does not advance. fancy-regex rejects
            // quantified lookarounds, so write the equivalent alternation.
            if min == 0 {
                if lazy {
                    let _ = write!(self.out, "{open}(?:|{body}){close}");
                } else {
                    let _ = write!(self.out, "{open}(?:{body}|){close}");
                }
            } else {
                let _ = write!(self.out, "{open}(?:{body}){close}");
            }
            return;
        }
        let quant = match (min, max) {
            (0, 1) => "?".to_owned(),
            (0, m) if m == MAXREPEAT => "*".to_owned(),
            (1, m) if m == MAXREPEAT => "+".to_owned(),
            (n, m) if m == MAXREPEAT => format!("{{{n},}}"),
            (n, m) if n == m => format!("{{{n}}}"),
            (n, m) => format!("{{{n},{m}}}"),
        };
        let unrolled = if max == MAXREPEAT { min } else { max };
        // An item that can match empty and captures: CPython takes one last *empty*
        // iteration (`(a|)*` on "aa" leaves group 1 at 2..2), which the delegate NFA skips
        // but fancy-regex's backtracking VM reproduces.
        let empty_capture = lo == 0 && max > 1 && has_capture(item);
        let body = if unrolled > self.hard_threshold || empty_capture {
            // Same matches, but a "hard" body makes fancy-regex run the repeat on its VM
            // with a counter: an atomic group around a single-character item, an empty
            // lookahead otherwise.
            if matches!(item, [Node::Literal(_) | Node::NotLiteral(_) | Node::Any | Node::In(_)]) {
                format!("(?>{body})")
            } else {
                format!("(?=){body}")
            }
        } else {
            body
        };
        let lazy_mark = if lazy { "?" } else { "" };
        let _ = write!(self.out, "{open}(?:{body}){quant}{lazy_mark}{close}");
    }
}

/// Whether `nodes` contain a capturing group.
fn has_capture(nodes: &[Node]) -> bool {
    nodes.iter().any(|n| match n {
        Node::Subpattern { group, p, .. } => group.is_some() || has_capture(p),
        Node::Branch(items) => items.iter().any(|i| has_capture(i)),
        Node::Repeat { item, .. } => has_capture(item),
        Node::Atomic(p) | Node::Assert { p, .. } => has_capture(p),
        Node::GroupRefExists { yes, no, .. } => has_capture(yes) || no.as_deref().is_some_and(has_capture),
        Node::Literal(_) | Node::NotLiteral(_) | Node::Any | Node::In(_) | Node::At(_) | Node::GroupRef(_) => false,
    })
}
