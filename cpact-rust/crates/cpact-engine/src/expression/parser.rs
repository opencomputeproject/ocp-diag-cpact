// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The PEG parser driver of CPython 3.11.9 (`Parser/pegen.c`, `Parser/pegen_errors.c`,
//! `Parser/pegen.h`) for the `eval` and `fstring` start rules: token fetching
//! (`_PyPegen_fill_token`, `initialize_token`), memoization (`_PyPegen_is_memoized`,
//! `_PyPegen_update_memo`, left recursion), the `MAXSTACK` recursion limit, the second
//! error pass with `invalid_*` rules (`_PyPegen_run_parser`), and every error location
//! helper (`RAISE_SYNTAX_ERROR*`, `_PyPegen_raise_error_known_location`,
//! `_Pypegen_set_syntax_error`, `_PyPegen_tokenize_full_source_to_check_for_errors`).
//!
//! The grammar rules live in `rules.rs` / `rules_more.rs` / `rules_invalid.rs`, one Rust
//! function per generated C function (helper `_tmp_N` / `_loop_N` / `_gather_N` rules
//! are kept wherever they count toward the `MAXSTACK` depth on a nesting path).

use std::collections::HashMap;
use std::sync::Arc;

use cpact_pyshim::py_exception::SyntaxErrorArgs;

use super::ast::{E, Expr, ExprKind};
use super::tokenizer::{
    DEDENT, Done, ENDMARKER, ERRORTOKEN, FILENAME, INDENT, NAME, NEWLINE, PyErr, STRING, Tok, char_len, decode_replace,
    keyword_type,
};

/// `MAXSTACK` (non-WASI builds).
const MAXSTACK: usize = 6000;

/// `CURRENT_POS`.
pub(crate) const CURRENT_POS: i64 = -5;

/// A token as `Parser/pegen.h` stores it.
#[derive(Clone, Debug)]
pub(crate) struct Token {
    pub(crate) kind: u16,
    pub(crate) start: Option<usize>,
    pub(crate) end: Option<usize>,
    pub(crate) lineno: i64,
    pub(crate) col_offset: i64,
    pub(crate) end_lineno: i64,
    pub(crate) end_col_offset: i64,
    /// `token->level` (parenthesis depth when the token was read).
    pub(crate) level: usize,
}

/// The memoized rules (`*_type` constants of `parser.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Memo {
    Expression,
    StarExpression,
    Disjunction,
    Conjunction,
    Inversion,
    BitwiseOr,
    BitwiseXor,
    BitwiseAnd,
    ShiftExpr,
    Sum,
    Term,
    Factor,
    AwaitPrimary,
    Primary,
    Strings,
    Arguments,
    StarTarget,
    TargetWithStarAtom,
    TPrimary,
    InvalidNamedExpression,
}

/// A location (`lineno`, `col_offset`, `end_lineno`, `end_col_offset`) of a token or node.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Loc {
    pub(crate) lineno: i64,
    pub(crate) col: i64,
    pub(crate) end_lineno: i64,
    pub(crate) end_col: i64,
}

impl From<&Expr> for Loc {
    fn from(e: &Expr) -> Self {
        Self { lineno: e.lineno, col: e.col_offset, end_lineno: e.end_lineno, end_col: e.end_col_offset }
    }
}

impl From<&Token> for Loc {
    fn from(t: &Token) -> Self {
        Self { lineno: t.lineno, col: t.col_offset, end_lineno: t.end_lineno, end_col: t.end_col_offset }
    }
}

pub(crate) struct Parser {
    pub(crate) tok: Tok,
    pub(crate) tokens: Vec<Token>,
    pub(crate) mark: usize,
    level: usize,
    pub(crate) error_indicator: bool,
    pub(crate) call_invalid_rules: bool,
    pub(crate) known_err_token: Option<usize>,
    memo: HashMap<(usize, Memo), (Option<E>, usize)>,
    /// `p->start_rule == Py_fstring_input`.
    pub(crate) fstring_mode: bool,
    pub(crate) starting_lineno: i64,
    pub(crate) starting_col_offset: i64,
}

/// One alternative of a rule: `None` items did not match (mark restored); `Some(res)` the
/// items matched and `res` is the action's result (the rule returns it, even `None`).
macro_rules! alt {
    ($p:ident, $mark:ident, $body:block) => {
        if $p.error_indicator {
            return None;
        }
        #[allow(clippy::redundant_closure_call)]
        if let Some(res) = (|$p: &mut Parser| -> Option<_> { $body })($p) {
            return res;
        }
        $p.mark = $mark;
    };
}
pub(crate) use alt;

/// An `invalid_*` alternative (active only in the second pass); such rules only raise.
macro_rules! inv {
    ($p:ident, $mark:ident, $f:expr) => {
        if $p.call_invalid_rules {
            if $p.error_indicator {
                return None;
            }
            let _ = $f($p);
            $p.mark = $mark;
        }
    };
}
pub(crate) use inv;

impl Parser {
    pub(crate) fn new(tok: Tok, fstring_mode: bool) -> Self {
        Self {
            tok,
            tokens: Vec::new(),
            mark: 0,
            level: 0,
            error_indicator: false,
            call_invalid_rules: false,
            known_err_token: None,
            memo: HashMap::new(),
            fstring_mode,
            starting_lineno: 0,
            starting_col_offset: 0,
        }
    }

    // ------------------------------------------------------------------ levels

    /// `if (p->level++ == MAXSTACK) {...} if (p->error_indicator) {...}`.
    pub(crate) fn enter(&mut self) -> bool {
        self.enter_nocheck();
        if self.error_indicator {
            self.leave();
            return false;
        }
        true
    }

    /// The level bump of a left-recursive rule's wrapper (no error check).
    pub(crate) fn enter_nocheck(&mut self) {
        if self.level == MAXSTACK {
            self.error_indicator = true;
            self.tok.err = Some(PyErr::NoMemory);
        }
        self.level = self.level.saturating_add(1);
    }

    pub(crate) fn leave(&mut self) {
        self.level = self.level.saturating_sub(1);
    }

    // ------------------------------------------------------------------ tokens

    pub(crate) fn fill(&self) -> usize {
        self.tokens.len()
    }

    pub(crate) fn token(&self, i: usize) -> Option<&Token> {
        self.tokens.get(i)
    }

    pub(crate) fn token_loc(&self, i: usize) -> Loc {
        self.tokens.get(i).map_or(Loc { lineno: 0, col: -1, end_lineno: 0, end_col: -1 }, Loc::from)
    }

    pub(crate) fn token_bytes(&self, i: usize) -> &[u8] {
        match self.tokens.get(i) {
            Some(Token { start: Some(s), end: Some(e), .. }) => self.tok.slice(*s, *e),
            // CATCH-ALL: tokens without text (ENDMARKER, INDENT, DEDENT, errors).
            _ => &[],
        }
    }

    /// `_PyPegen_fill_token` + `initialize_token`; `false` on a tokenizer error.
    pub(crate) fn fill_token(&mut self) -> bool {
        let raw = self.tok.get();
        let kind = if raw.kind == NAME {
            match (raw.start, raw.end) {
                (Some(s), Some(e)) => keyword_type(self.tok.slice(s, e)),
                // CATCH-ALL: a NAME always has text.
                _ => NAME,
            }
        } else {
            raw.kind
        };
        let (line_start, lineno) =
            if raw.kind == STRING { (self.tok.multi_line_start, self.tok.first_lineno) } else { (self.tok.line_start, self.tok.lineno) };
        let col = match raw.start {
            Some(s) if s >= line_start => i64::try_from(s.saturating_sub(line_start)).unwrap_or(-1),
            // CATCH-ALL: no start pointer.
            _ => -1,
        };
        let end_col = match raw.end {
            Some(e) if e >= self.tok.line_start => i64::try_from(e.saturating_sub(self.tok.line_start)).unwrap_or(-1),
            // CATCH-ALL: no end pointer.
            _ => -1,
        };
        let on_start_line = self.tok.lineno == self.starting_lineno;
        let token = Token {
            kind,
            start: raw.start,
            end: raw.end,
            lineno,
            col_offset: if on_start_line { self.starting_col_offset.saturating_add(col) } else { col },
            end_lineno: self.tok.lineno,
            end_col_offset: if on_start_line { self.starting_col_offset.saturating_add(end_col) } else { end_col },
            level: self.tok.level,
        };
        self.tokens.push(token);
        if raw.kind == ERRORTOKEN {
            self.tokenizer_error();
            return false;
        }
        true
    }

    /// Fetch the token at `mark` if needed; `false` (error indicator set) on failure.
    pub(crate) fn ensure_token(&mut self) -> bool {
        if self.mark == self.fill() && !self.fill_token() {
            self.error_indicator = true;
            return false;
        }
        true
    }

    /// `_PyPegen_expect_token`.
    pub(crate) fn expect(&mut self, kind: u16) -> Option<usize> {
        if !self.ensure_token() {
            return None;
        }
        let t = self.tokens.get(self.mark)?;
        if t.kind != kind {
            return None;
        }
        let i = self.mark;
        self.mark = self.mark.saturating_add(1);
        Some(i)
    }

    /// `(x = _PyPegen_expect_token(p, kind), !p->error_indicator)` (an optional token).
    pub(crate) fn opt_tok(&mut self, kind: u16) -> Option<Option<usize>> {
        let t = self.expect(kind);
        if self.error_indicator { None } else { Some(t) }
    }

    /// `_PyPegen_lookahead_with_int(positive, _PyPegen_expect_token, p, kind)`.
    pub(crate) fn la_tok(&mut self, positive: bool, kind: u16) -> bool {
        let mark = self.mark;
        let r = self.expect(kind).is_some();
        self.mark = mark;
        r == positive
    }

    /// `_PyPegen_lookahead(positive, func, p)`.
    pub(crate) fn la<T>(&mut self, positive: bool, f: impl FnOnce(&mut Self) -> Option<T>) -> bool {
        let mark = self.mark;
        let r = f(self).is_some();
        self.mark = mark;
        r == positive
    }

    /// The start position of the node a rule builds (`EXTRA`).
    pub(crate) fn start_pos(&mut self) -> Option<(i64, i64)> {
        if !self.ensure_token() {
            return None;
        }
        let t = self.tokens.get(self.mark)?;
        Some((t.lineno, t.col_offset))
    }

    /// `_PyPegen_get_last_nonnwhitespace_token` (the end of `EXTRA`).
    fn end_pos(&self) -> (i64, i64) {
        let mut token = None;
        let mut m = self.mark;
        while m > 0 {
            m = m.saturating_sub(1);
            token = self.tokens.get(m);
            if let Some(t) = token
                && t.kind != ENDMARKER
                && (t.kind < NEWLINE || t.kind > DEDENT)
            {
                break;
            }
        }
        token.map_or((0, 0), |t| (t.end_lineno, t.end_col_offset))
    }

    /// A node spanning from `start` to the last consumed token.
    pub(crate) fn node(&self, kind: ExprKind, start: (i64, i64)) -> E {
        let (end_lineno, end_col_offset) = self.end_pos();
        Arc::new(Expr { kind, lineno: start.0, col_offset: start.1, end_lineno, end_col_offset })
    }

    /// A node at a token's location.
    pub(crate) fn node_at(&self, kind: ExprKind, t: usize) -> E {
        let l = self.token_loc(t);
        Arc::new(Expr { kind, lineno: l.lineno, col_offset: l.col, end_lineno: l.end_lineno, end_col_offset: l.end_col })
    }

    // ------------------------------------------------------------------ memo

    /// `_PyPegen_is_memoized`: `Some(result)` on a hit (or a fill error).
    pub(crate) fn is_memoized(&mut self, rule: Memo) -> Option<Option<E>> {
        if self.mark == self.fill() && !self.fill_token() {
            self.error_indicator = true;
            return Some(None);
        }
        let (node, end) = self.memo.get(&(self.mark, rule))?.clone();
        self.mark = end;
        Some(node)
    }

    /// `_PyPegen_insert_memo` / `_PyPegen_update_memo` (the entry ends at `p->mark`).
    pub(crate) fn update_memo(&mut self, mark: usize, rule: Memo, node: Option<E>) {
        self.memo.insert((mark, rule), (node, self.mark));
    }

    // ------------------------------------------------------------------ errors

    fn set_err(&mut self, err: PyErr) {
        self.tok.err = Some(err);
    }

    /// `_PyPegen_raise_error_known_location` (columns already 1-based, or `CURRENT_POS`).
    pub(crate) fn raise_known_location(
        &mut self,
        class: &'static str,
        lineno: i64,
        col_offset: i64,
        end_lineno: i64,
        end_col_offset: i64,
        msg: &str,
    ) {
        if self.error_indicator && self.tok.err.is_some() {
            return;
        }
        self.error_indicator = true;
        let end_lineno = if end_lineno == CURRENT_POS { self.tok.lineno } else { end_lineno };
        let mut end_col_offset = if end_col_offset == CURRENT_POS {
            i64::try_from(self.tok.cur.saturating_sub(self.tok.line_start)).unwrap_or(0)
        } else {
            end_col_offset
        };
        let mut col_offset = col_offset;
        let msg = if self.fstring_mode { format!("f-string: {msg}") } else { msg.to_owned() };
        let error_line = if self.tok.lineno <= lineno && self.tok.inp > self.tok.buf {
            decode_replace(self.tok.slice(self.tok.buf, self.tok.inp))
        } else {
            self.error_line_from_buffers(lineno)
        };
        if self.fstring_mode {
            col_offset = col_offset.saturating_sub(self.starting_col_offset);
            end_col_offset = end_col_offset.saturating_sub(self.starting_col_offset);
        }
        let Some(col_number) = byte_offset_to_character_offset(&error_line, col_offset) else {
            self.set_err(PyErr::System("Negative size passed to PyUnicode_New".to_owned()));
            return;
        };
        let mut end_col_number = end_col_offset;
        if end_col_offset > 0 {
            let Some(n) = byte_offset_to_character_offset(&error_line, end_col_offset) else {
                self.set_err(PyErr::System("Negative size passed to PyUnicode_New".to_owned()));
                return;
            };
            end_col_number = n;
        }
        self.set_err(PyErr::Syntax {
            class,
            args: Box::new(SyntaxErrorArgs {
                msg,
                filename: Some(FILENAME.to_owned()),
                lineno: Some(lineno),
                offset: Some(col_number),
                text: Some(error_line),
                end_lineno: Some(end_lineno),
                end_offset: Some(end_col_number),
            }),
        });
    }

    /// `get_error_line_from_tokenizer_buffers`.
    fn error_line_from_buffers(&self, lineno: i64) -> String {
        let relative = if self.starting_lineno != 0 {
            lineno.saturating_sub(self.starting_lineno).saturating_add(1)
        } else {
            lineno
        };
        let src = &self.tok.src;
        let buf_end = self.tok.inp;
        let mut cur = 0usize;
        let mut i = 1i64;
        while i < relative {
            let Some(nl) = src.get(cur..).and_then(|s| s.iter().position(|&b| b == b'\n')) else { break };
            let next = cur.saturating_add(nl).saturating_add(1);
            if next > buf_end {
                break;
            }
            cur = next;
            i = i.saturating_add(1);
        }
        let rest = src.get(cur..).unwrap_or(&[]);
        let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        decode_replace(rest.get(..end).unwrap_or(&[]))
    }

    /// `RAISE_ERROR_KNOWN_LOCATION` (0-based columns, `+1` applied here).
    pub(crate) fn raise_at(&mut self, class: &'static str, lineno: i64, col: i64, end_lineno: i64, end_col: i64, msg: &str) {
        let c = if col == CURRENT_POS { CURRENT_POS } else { col.saturating_add(1) };
        let ec = if end_col == CURRENT_POS { CURRENT_POS } else { end_col.saturating_add(1) };
        self.raise_known_location(class, lineno, c, end_lineno, ec, msg);
    }

    /// `RAISE_SYNTAX_ERROR_KNOWN_LOCATION(a, msg)`.
    pub(crate) fn raise_loc(&mut self, a: Loc, msg: &str) {
        self.raise_at("SyntaxError", a.lineno, a.col, a.end_lineno, a.end_col, msg);
    }

    /// `RAISE_SYNTAX_ERROR_KNOWN_RANGE(a, b, msg)`.
    pub(crate) fn raise_range(&mut self, a: Loc, b: Loc, msg: &str) {
        self.raise_at("SyntaxError", a.lineno, a.col, b.end_lineno, b.end_col, msg);
    }

    /// `RAISE_SYNTAX_ERROR_STARTING_FROM(a, msg)`.
    pub(crate) fn raise_from(&mut self, a: Loc, msg: &str) {
        self.raise_at("SyntaxError", a.lineno, a.col, CURRENT_POS, CURRENT_POS, msg);
    }

    /// `_PyPegen_raise_error` (`RAISE_SYNTAX_ERROR` / `RAISE_INDENTATION_ERROR`): at the
    /// last token read (or `p->known_err_token`).
    pub(crate) fn raise_error(&mut self, class: &'static str, msg: &str) {
        if self.error_indicator && self.tok.err.is_some() {
            return;
        }
        if self.fill() == 0 {
            self.raise_known_location(class, 0, 0, 0, -1, msg);
            return;
        }
        let ti = self.known_err_token.unwrap_or_else(|| self.fill().saturating_sub(1));
        let t = self.token_loc(ti);
        let col_offset = if t.col == -1 {
            if self.tok.cur == self.tok.buf {
                0
            } else {
                i64::try_from(self.tok.cur.saturating_sub(self.tok.line_start)).unwrap_or(0)
            }
        } else {
            t.col.saturating_add(1)
        };
        let end_col_offset = if t.end_col == -1 { -1 } else { t.end_col.saturating_add(1) };
        self.raise_known_location(class, t.lineno, col_offset, t.end_lineno, end_col_offset, msg);
    }

    pub(crate) fn raise_syntax(&mut self, msg: &str) {
        self.raise_error("SyntaxError", msg);
    }

    /// `raise_unclosed_parentheses_error`.
    fn raise_unclosed_parentheses(&mut self) {
        let i = self.tok.level.saturating_sub(1);
        let lineno = self.tok.parenlinenostack.get(i).copied().unwrap_or(0);
        let col = self.tok.parencolstack.get(i).copied().unwrap_or(0);
        let c = char::from(self.tok.parenstack.get(i).copied().unwrap_or(b'('));
        self.raise_at("SyntaxError", lineno, col, lineno, -1, &format!("'{c}' was never closed"));
    }

    /// `_Pypegen_tokenizer_error`.
    fn tokenizer_error(&mut self) {
        if self.tok.err.is_some() {
            return;
        }
        let (class, msg, col_offset) = match self.tok.done {
            Done::Eof => {
                if self.tok.level > 0 {
                    self.raise_unclosed_parentheses();
                } else {
                    self.raise_syntax("unexpected EOF while parsing");
                }
                return;
            }
            Done::Dedent => {
                self.raise_error("IndentationError", "unindent does not match any outer indentation level");
                return;
            }
            Done::TabSpace => ("TabError", "inconsistent use of tabs and spaces in indentation", -1),
            Done::TooDeep => ("IndentationError", "too many levels of indentation", -1),
            Done::LineCont => (
                "SyntaxError",
                "unexpected character after line continuation character",
                i64::try_from(self.tok.cur.saturating_sub(self.tok.buf)).unwrap_or(0).saturating_sub(1),
            ),
            Done::Ok | Done::Error | Done::Eofs | Done::Eols => ("SyntaxError", "unknown parsing error", -1),
        };
        let lineno = self.tok.lineno;
        self.raise_at(class, lineno, col_offset.max(0), lineno, -1, msg);
    }

    /// `_PyPegen_tokenize_full_source_to_check_for_errors`.
    fn tokenize_full_source_to_check_for_errors(&mut self) {
        let saved = self.tok.err.take();
        let ti = self.known_err_token.unwrap_or_else(|| self.fill().saturating_sub(1));
        let current_err_line = self.token_loc(ti).lineno;
        loop {
            let raw = self.tok.get();
            if raw.kind == ERRORTOKEN {
                if self.tok.err.is_some() {
                    break;
                }
                if self.tok.level != 0 {
                    let i = self.tok.level.saturating_sub(1);
                    let error_lineno = self.tok.parenlinenostack.get(i).copied().unwrap_or(0);
                    if current_err_line > error_lineno {
                        self.raise_unclosed_parentheses();
                    }
                }
                break;
            }
            if raw.kind == ENDMARKER {
                break;
            }
        }
        if self.tok.err.is_none() {
            self.tok.err = saved;
        }
    }

    /// `_Pypegen_set_syntax_error`.
    fn set_syntax_error(&mut self, last_token: usize) {
        if let Some(err) = &self.tok.err {
            let is_tok_ok = self.tok.done == Done::Ok;
            if is_tok_ok && matches!(err, PyErr::Syntax { .. }) {
                self.tokenize_full_source_to_check_for_errors();
            }
            return;
        }
        if self.fill() == 0 {
            self.raise_syntax("error at start before reading any input");
        }
        let lt = self.tokens.get(last_token).cloned();
        if let Some(t) = &lt {
            if t.kind == ERRORTOKEN && self.tok.done == Done::Eof {
                if self.tok.level > 0 {
                    self.raise_unclosed_parentheses();
                } else {
                    self.raise_syntax("unexpected EOF while parsing");
                }
                return;
            }
            if t.kind == INDENT || t.kind == DEDENT {
                self.raise_error("IndentationError", if t.kind == INDENT { "unexpected indent" } else { "unexpected unindent" });
                return;
            }
            self.raise_loc(Loc::from(t), "invalid syntax");
        }
        self.tokenize_full_source_to_check_for_errors();
    }

    /// `_PyPegen_run_parser` with `start` as the start rule.
    pub(crate) fn run(&mut self, start: fn(&mut Self) -> Option<E>) -> Result<E, PyErr> {
        if let Some(res) = start(self) {
            return Ok(res);
        }
        if let Some(err) = &self.tok.err
            && !matches!(err, PyErr::Syntax { .. })
        {
            return Err(err.clone());
        }
        let last_token = self.fill().saturating_sub(1);
        self.memo.clear();
        self.mark = 0;
        self.call_invalid_rules = true;
        let _ = start(self);
        self.set_syntax_error(last_token);
        Err(self.tok.err.take().unwrap_or_else(|| PyErr::System("error return without exception set".to_owned())))
    }
}

/// `_PyPegen_byte_offset_to_character_offset`; `None` for a negative offset.
fn byte_offset_to_character_offset(line: &str, col_offset: i64) -> Option<i64> {
    let bytes = line.as_bytes();
    let len = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let col = col_offset.min(len.saturating_add(1));
    let n = usize::try_from(col).ok()?;
    if n > bytes.len() {
        // The terminating NUL is decoded as one more character.
        return Some(char_len(bytes).saturating_add(1));
    }
    Some(char_len(bytes.get(..n).unwrap_or(&[])))
}

/// `rule(p)`: one level of `p->level` around a rule body.
pub(crate) fn rule<T>(p: &mut Parser, f: impl FnOnce(&mut Parser) -> Option<T>) -> Option<T> {
    if !p.enter() {
        return None;
    }
    let r = f(p);
    p.leave();
    r
}

/// A memoized rule (`(memo)` in the grammar).
pub(crate) fn memo_rule(p: &mut Parser, id: Memo, f: impl FnOnce(&mut Parser) -> Option<E>) -> Option<E> {
    if !p.enter() {
        return None;
    }
    if let Some(r) = p.is_memoized(id) {
        p.leave();
        return r;
    }
    let mark = p.mark;
    let r = f(p);
    if !p.error_indicator {
        p.update_memo(mark, id, r.clone());
    }
    p.leave();
    r
}

/// A left-recursive rule's wrapper (grows the seed through the memo).
pub(crate) fn left_rec(p: &mut Parser, id: Memo, raw: fn(&mut Parser) -> Option<E>) -> Option<E> {
    p.enter_nocheck();
    if let Some(r) = p.is_memoized(id) {
        p.leave();
        return r;
    }
    let mark = p.mark;
    let mut resmark = p.mark;
    let mut res: Option<E> = None;
    loop {
        p.update_memo(mark, id, res.clone());
        p.mark = mark;
        let raw_res = raw(p);
        if p.error_indicator {
            p.leave();
            return None;
        }
        match raw_res {
            Some(r) if p.mark > resmark => {
                resmark = p.mark;
                res = Some(r);
            }
            // CATCH-ALL: no result or no progress ends the loop.
            _ => break,
        }
    }
    p.mark = resmark;
    p.leave();
    res
}

/// A single-alternative helper rule (`_tmp_N`): `f` returns `None` when the items do not
/// match, `Some(action result)` otherwise.
pub(crate) fn tmp<T>(p: &mut Parser, f: impl FnOnce(&mut Parser) -> Option<Option<T>>) -> Option<T> {
    rule(p, |p| {
        let mark = p.mark;
        if p.error_indicator {
            return None;
        }
        match f(p) {
            Some(res) => res,
            None => {
                p.mark = mark;
                None
            }
        }
    })
}

/// `_loop0_N`: zero or more `f`.
pub(crate) fn loop0<T>(p: &mut Parser, mut f: impl FnMut(&mut Parser) -> Option<T>) -> Option<Vec<T>> {
    rule(p, |p| {
        let mut mark = p.mark;
        if p.error_indicator {
            return None;
        }
        let mut out = Vec::new();
        while let Some(x) = f(p) {
            out.push(x);
            mark = p.mark;
        }
        p.mark = mark;
        Some(out)
    })
}

/// `_loop1_N`: one or more `f`.
pub(crate) fn loop1<T>(p: &mut Parser, mut f: impl FnMut(&mut Parser) -> Option<T>) -> Option<Vec<T>> {
    rule(p, |p| {
        let mut mark = p.mark;
        if p.error_indicator {
            return None;
        }
        let mut out = Vec::new();
        while let Some(x) = f(p) {
            out.push(x);
            mark = p.mark;
        }
        p.mark = mark;
        if out.is_empty() || p.error_indicator {
            return None;
        }
        Some(out)
    })
}

/// `_gather_N`: `elem (sep elem)*` (the `(sep elem)*` part is its own `_loop0_M` rule).
pub(crate) fn gather<T>(p: &mut Parser, sep: u16, elem: impl Fn(&mut Parser) -> Option<T>) -> Option<Vec<T>> {
    rule(p, |p| {
        let mark = p.mark;
        if p.error_indicator {
            return None;
        }
        let r = (|| {
            let first = elem(p)?;
            let rest = loop0(p, |p| {
                p.expect(sep)?;
                elem(p)
            })?;
            let mut v = vec![first];
            v.extend(rest);
            Some(v)
        })();
        if r.is_none() {
            p.mark = mark;
        }
        r
    })
}
