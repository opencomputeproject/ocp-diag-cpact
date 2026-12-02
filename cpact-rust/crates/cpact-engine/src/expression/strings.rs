// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! String literals of CPython 3.11.9 (`Parser/string_parser.c`,
//! `_PyPegen_concatenate_strings` in `Parser/action_helpers.c`): prefixes, quote
//! stripping, `unicode-escape` / bytes escape decoding with their exception texts,
//! implicit concatenation, and f-strings (`fstring_find_literal`, `fstring_find_expr`,
//! `fstring_compile_expr` with its sub-parser and location shifts).
//!
//! Invalid escape sequences only issue a `DeprecationWarning`, which the default warning
//! filters ignore for `<unknown>`; nothing is printed.
//!
//! `\N{name}` knows the names of U+0020..U+007E and U+00A0..U+00FF only (CPython's full
//! Unicode name database is not embedded): other names are reported as unknown.

use std::sync::Arc;

use super::ast::{E, Expr, ExprKind};
use super::parser::Parser;
use super::rules::fstring;
use super::tokenizer::{PyErr, Tok};
use super::value::Value;

/// A decoded literal piece of one token.
enum Piece {
    Str(String),
    Bytes(Vec<u8>),
    /// An f-string body: byte range inside the token text.
    FStr(usize, usize),
}

/// `FstringParser`.
#[derive(Default)]
struct FState {
    last_str: Option<String>,
    exprs: Vec<E>,
    fmode: bool,
}

impl FState {
    /// `_PyPegen_FstringParser_ConcatAndDel`.
    fn concat(&mut self, s: String) {
        if s.is_empty() {
            return;
        }
        match &mut self.last_str {
            Some(last) => last.push_str(&s),
            None => self.last_str = Some(s),
        }
    }
}

const MAXLEVEL: usize = 200;

fn is_hex(c: u8) -> bool {
    c.is_ascii_hexdigit()
}

fn hex_val(c: u8) -> u32 {
    char::from(c).to_digit(16).unwrap_or(0)
}

/// `str(UnicodeDecodeError('unicodeescape', buf, start, end, reason))`.
fn unicode_escape_error(buf: &[u8], start: usize, end: usize, reason: &str) -> String {
    if start < buf.len() && end == start.saturating_add(1) {
        let byte = buf.get(start).copied().unwrap_or(0);
        format!("'unicodeescape' codec can't decode byte 0x{byte:02x} in position {start}: {reason}")
    } else {
        format!("'unicodeescape' codec can't decode bytes in position {start}-{}: {reason}", end.saturating_sub(1))
    }
}

/// `ucnhash_capi->getcode(name, namelen, &ch, 0)` for `\N{...}`: Unicode 14 names, aliases,
/// Hangul syllables and CJK unified ideographs (`cpact_pyshim::py_unicodedata`). The name
/// bytes come from the transformed buffer, so a non-ASCII character there (now `\UXXXXXXXX`)
/// never matches.
fn lookup_name(name: &[u8]) -> Option<char> {
    std::str::from_utf8(name).ok().and_then(cpact_pyshim::py_unicodedata::lookup_name)
}

fn push_cp(out: &mut String, cp: u32) {
    out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
}

/// `_PyUnicode_DecodeUnicodeEscapeInternal` (strict) over the transformed buffer.
fn decode_unicode_escape(buf: &[u8]) -> Result<String, String> {
    let n = buf.len();
    let mut out = String::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        let c = buf.get(i).copied().unwrap_or(0);
        i = i.saturating_add(1);
        if c != b'\\' {
            out.push(char::from(c));
            continue;
        }
        let startinpos = i.saturating_sub(1);
        let Some(&c) = buf.get(i) else {
            return Err(unicode_escape_error(buf, startinpos, i, "\\ at end of string"));
        };
        i = i.saturating_add(1);
        match c {
            b'\n' => {}
            b'\\' => out.push('\\'),
            b'\'' => out.push('\''),
            b'"' => out.push('"'),
            b'b' => out.push('\u{8}'),
            b'f' => out.push('\u{c}'),
            b't' => out.push('\t'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b'v' => out.push('\u{b}'),
            b'a' => out.push('\u{7}'),
            b'0'..=b'7' => {
                let mut ch = u32::from(c.saturating_sub(b'0'));
                for _ in 0..2 {
                    match buf.get(i) {
                        Some(&d) if (b'0'..=b'7').contains(&d) => {
                            ch = (ch << 3) | u32::from(d.saturating_sub(b'0'));
                            i = i.saturating_add(1);
                        }
                        // CATCH-ALL: not an octal digit ends the escape.
                        _ => break,
                    }
                }
                push_cp(&mut out, ch);
            }
            b'x' | b'u' | b'U' => {
                let (count, message) = match c {
                    b'x' => (2, "truncated \\xXX escape"),
                    b'u' => (4, "truncated \\uXXXX escape"),
                    // CATCH-ALL: `U`.
                    _ => (8, "truncated \\UXXXXXXXX escape"),
                };
                let mut ch: u32 = 0;
                for _ in 0..count {
                    let Some(&d) = buf.get(i) else {
                        return Err(unicode_escape_error(buf, startinpos, i, message));
                    };
                    if !is_hex(d) {
                        return Err(unicode_escape_error(buf, startinpos, i, message));
                    }
                    ch = (ch << 4) | hex_val(d);
                    i = i.saturating_add(1);
                }
                if ch > 0x10_FFFF {
                    return Err(unicode_escape_error(buf, startinpos, i, "illegal Unicode character"));
                }
                push_cp(&mut out, ch);
            }
            b'N' => {
                let message = "malformed \\N character escape";
                let Some(&brace) = buf.get(i) else {
                    return Err(unicode_escape_error(buf, startinpos, i, message));
                };
                if brace != b'{' {
                    return Err(unicode_escape_error(buf, startinpos, i, message));
                }
                i = i.saturating_add(1);
                let start = i;
                while i < n && buf.get(i) != Some(&b'}') {
                    i = i.saturating_add(1);
                }
                if i >= n {
                    return Err(unicode_escape_error(buf, startinpos, i, message));
                }
                if i == start {
                    return Err(unicode_escape_error(buf, startinpos, i, message));
                }
                let name = buf.get(start..i).unwrap_or(&[]);
                i = i.saturating_add(1);
                match lookup_name(name) {
                    Some(ch) => out.push(ch),
                    None => return Err(unicode_escape_error(buf, startinpos, i, "unknown Unicode character name")),
                }
            }
            other => {
                out.push('\\');
                out.push(char::from(other));
            }
        }
    }
    Ok(out)
}

/// `decode_unicode_with_escapes`: non-ASCII characters become `\UXXXXXXXX` (and a
/// backslash before one, or at the end, becomes `\u005c`) before decoding, so error
/// positions refer to that transformed buffer.
fn decode_unicode_with_escapes(s: &[u8]) -> Result<String, PyErr> {
    let mut buf: Vec<u8> = Vec::with_capacity(s.len().saturating_mul(2));
    let mut i = 0usize;
    let end = s.len();
    while i < end {
        if s.get(i) == Some(&b'\\') {
            buf.push(b'\\');
            i = i.saturating_add(1);
            if i >= end || s.get(i).is_some_and(|&c| c & 0x80 != 0) {
                buf.extend_from_slice(b"u005c");
                if i >= end {
                    break;
                }
            }
        }
        if s.get(i).is_some_and(|&c| c & 0x80 != 0) {
            let run_start = i;
            while i < end && s.get(i).is_some_and(|&c| c & 0x80 != 0) {
                i = i.saturating_add(1);
            }
            for ch in String::from_utf8_lossy(s.get(run_start..i).unwrap_or(&[])).chars() {
                buf.extend_from_slice(format!("\\U{:08x}", u32::from(ch)).as_bytes());
            }
        } else if let Some(&c) = s.get(i) {
            buf.push(c);
            i = i.saturating_add(1);
        }
    }
    decode_unicode_escape(&buf).map_err(PyErr::Unicode)
}

/// `_PyBytes_DecodeEscape` (strict).
fn decode_bytes_with_escapes(s: &[u8]) -> Result<Vec<u8>, PyErr> {
    let n = s.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        let c = s.get(i).copied().unwrap_or(0);
        if c != b'\\' {
            out.push(c);
            i = i.saturating_add(1);
            continue;
        }
        i = i.saturating_add(1);
        let Some(&e) = s.get(i) else {
            return Err(PyErr::Value("Trailing \\ in string".to_owned()));
        };
        i = i.saturating_add(1);
        match e {
            b'\n' => {}
            b'\\' => out.push(b'\\'),
            b'\'' => out.push(b'\''),
            b'"' => out.push(b'"'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b'v' => out.push(11),
            b'a' => out.push(7),
            b'0'..=b'7' => {
                let mut v = u32::from(e.saturating_sub(b'0'));
                for _ in 0..2 {
                    match s.get(i) {
                        Some(&d) if (b'0'..=b'7').contains(&d) => {
                            v = (v << 3) | u32::from(d.saturating_sub(b'0'));
                            i = i.saturating_add(1);
                        }
                        // CATCH-ALL: not an octal digit ends the escape.
                        _ => break,
                    }
                }
                out.push(u8::try_from(v & 0xFF).unwrap_or(0));
            }
            b'x' => {
                match (s.get(i), s.get(i.saturating_add(1))) {
                    (Some(&d1), Some(&d2)) if i.saturating_add(1) < n && is_hex(d1) && is_hex(d2) => {
                        out.push(u8::try_from((hex_val(d1) << 4) | hex_val(d2)).unwrap_or(0));
                        i = i.saturating_add(2);
                    }
                    // CATCH-ALL: invalid hexadecimal digits.
                    _ => return Err(PyErr::Value(format!("invalid \\x escape at position {}", i.saturating_sub(2)))),
                }
            }
            _ => {
                out.push(b'\\');
                i = i.saturating_sub(1);
            }
        }
    }
    Ok(out)
}

fn constant(value: Value, first: &super::parser::Token, last: &super::parser::Token) -> E {
    Arc::new(Expr {
        kind: ExprKind::Constant { value },
        lineno: first.lineno,
        col_offset: first.col_offset,
        end_lineno: last.end_lineno,
        end_col_offset: last.end_col_offset,
    })
}

impl Parser {
    /// `_Pypegen_raise_decode_error`.
    fn raise_decode_error(&mut self) {
        let errtype = match &self.tok.err {
            Some(PyErr::Unicode(m)) => Some(format!("(unicode error) {m}")),
            Some(PyErr::Value(m)) => Some(format!("(value error) {m}")),
            // CATCH-ALL: a SyntaxError (or other) is kept.
            _ => None,
        };
        if let Some(msg) = errtype {
            self.tok.err = None;
            self.raise_syntax(&msg);
        }
    }

    /// `_PyPegen_parsestr`.
    fn parsestr(&mut self, t: usize) -> Result<(bool, bool, Piece), ()> {
        let bytes = self.token_bytes(t).to_vec();
        let mut idx = 0usize;
        let (mut bytesmode, mut rawmode, mut fmode) = (false, false, false);
        let mut quote = bytes.first().copied().unwrap_or(b'\'');
        if quote.is_ascii_alphabetic() {
            while !bytesmode || !rawmode {
                match quote {
                    b'b' | b'B' => bytesmode = true,
                    b'u' | b'U' => {}
                    b'r' | b'R' => rawmode = true,
                    b'f' | b'F' => fmode = true,
                    // CATCH-ALL: the opening quote ends the prefix.
                    _ => break,
                }
                idx = idx.saturating_add(1);
                quote = bytes.get(idx).copied().unwrap_or(b'\'');
            }
        }
        idx = idx.saturating_add(1);
        let mut len = bytes.len().saturating_sub(idx).saturating_sub(1);
        if len >= 4 && bytes.get(idx) == Some(&quote) && bytes.get(idx.saturating_add(1)) == Some(&quote) {
            idx = idx.saturating_add(2);
            len = len.saturating_sub(4);
        }
        let start = idx;
        let end = idx.saturating_add(len);
        if fmode {
            return Ok((false, rawmode, Piece::FStr(start, end)));
        }
        let content = bytes.get(start..end).unwrap_or(&[]).to_vec();
        rawmode = rawmode || !content.contains(&b'\\');
        if bytesmode {
            if bytes.get(start..).unwrap_or(&[]).iter().any(|&c| c >= 0x80) {
                let l = self.token_loc(t);
                self.raise_loc(l, "bytes can only contain ASCII literal characters");
                return Err(());
            }
            if rawmode {
                return Ok((true, rawmode, Piece::Bytes(content)));
            }
            return match decode_bytes_with_escapes(&content) {
                Ok(b) => Ok((true, rawmode, Piece::Bytes(b))),
                Err(e) => {
                    self.tok.err = Some(e);
                    Err(())
                }
            };
        }
        if rawmode {
            return Ok((false, rawmode, Piece::Str(String::from_utf8_lossy(&content).into_owned())));
        }
        match decode_unicode_with_escapes(&content) {
            Ok(s) => Ok((false, rawmode, Piece::Str(s))),
            Err(e) => {
                self.tok.err = Some(e);
                Err(())
            }
        }
    }

    /// `_PyPegen_concatenate_strings`.
    pub(crate) fn concatenate_strings(&mut self, toks: &[usize]) -> Option<E> {
        let r = self.concatenate_strings_inner(toks);
        if r.is_none() && self.tok.err.is_some() {
            self.raise_decode_error();
        }
        r
    }

    fn concatenate_strings_inner(&mut self, toks: &[usize]) -> Option<E> {
        let first = *toks.first()?;
        let last = *toks.last()?;
        let mut bytesmode = false;
        let mut bytes_str: Vec<u8> = Vec::new();
        let mut state = FState::default();
        for (i, &t) in toks.iter().enumerate() {
            let (this_bytes, this_raw, piece) = self.parsestr(t).ok()?;
            if i != 0 && bytesmode != this_bytes {
                self.raise_syntax("cannot mix bytes and nonbytes literals");
                return None;
            }
            bytesmode = this_bytes;
            match piece {
                Piece::FStr(start, end) => {
                    let text = self.token_bytes(t).to_vec();
                    let mut pos = start;
                    self.fstring_concat(&mut state, &text, &mut pos, end, this_raw, 0, first, t, last)?;
                }
                Piece::Bytes(b) => bytes_str.extend(b),
                Piece::Str(s) => state.concat(s),
            }
        }
        let (Some(ft), Some(lt)) = (self.token(first).cloned(), self.token(last).cloned()) else { return None };
        if bytesmode {
            return Some(constant(Value::Bytes(Arc::new(bytes_str)), &ft, &lt));
        }
        Some(self.fstring_finish(state, &ft, &lt))
    }

    /// `_PyPegen_FstringParser_Finish`.
    fn fstring_finish(&self, mut state: FState, first: &super::parser::Token, last: &super::parser::Token) -> E {
        if !state.fmode {
            return constant(Value::str(state.last_str.unwrap_or_default()), first, last);
        }
        if let Some(s) = state.last_str.take() {
            state.exprs.push(constant(Value::str(s), first, last));
        }
        Arc::new(Expr {
            kind: ExprKind::JoinedStr,
            lineno: first.lineno,
            col_offset: first.col_offset,
            end_lineno: last.end_lineno,
            end_col_offset: last.end_col_offset,
        })
    }

    /// `_PyPegen_FstringParser_ConcatFstring`.
    #[expect(clippy::too_many_arguments, reason = "mirrors the C function's parameters")]
    fn fstring_concat(
        &mut self,
        state: &mut FState,
        s: &[u8],
        pos: &mut usize,
        end: usize,
        raw: bool,
        recurse_lvl: u32,
        first: usize,
        t: usize,
        last: usize,
    ) -> Option<()> {
        state.fmode = true;
        loop {
            // fstring_find_literal_and_expr
            let (result, literal) = self.fstring_find_literal(s, pos, end, raw, recurse_lvl)?;
            if let Some(l) = literal {
                state.concat(l);
            }
            if result == 1 {
                continue;
            }
            if *pos >= end || s.get(*pos) == Some(&b'}') {
                break;
            }
            let (expr_text, expression) = self.fstring_find_expr(s, pos, end, raw, recurse_lvl, first, t, last)?;
            if let Some(text) = expr_text {
                state.concat(text);
            }
            if let Some(ls) = state.last_str.take() {
                let (Some(ft), Some(lt)) = (self.token(first).cloned(), self.token(last).cloned()) else { return None };
                state.exprs.push(constant(Value::str(ls), &ft, &lt));
            }
            state.exprs.push(expression);
        }
        if recurse_lvl == 0 && *pos < end.saturating_sub(1) {
            self.raise_syntax("f-string: unexpected end of string");
            return None;
        }
        if recurse_lvl != 0 && s.get(*pos) != Some(&b'}') {
            self.raise_syntax("f-string: expecting '}'");
            return None;
        }
        Some(())
    }

    /// `fstring_find_literal`: `(result, literal)`.
    fn fstring_find_literal(
        &mut self,
        s: &[u8],
        pos: &mut usize,
        end: usize,
        raw: bool,
        recurse_lvl: u32,
    ) -> Option<(u8, Option<String>)> {
        let literal_start = *pos;
        let mut i = *pos;
        let mut result = 0u8;
        let mut lit_end = None;
        while i < end {
            let mut ch = s.get(i).copied().unwrap_or(0);
            i = i.saturating_add(1);
            if !raw && ch == b'\\' && i < end {
                ch = s.get(i).copied().unwrap_or(0);
                i = i.saturating_add(1);
                if ch == b'N' {
                    if i < end {
                        let c = s.get(i).copied().unwrap_or(0);
                        i = i.saturating_add(1);
                        if c == b'{' {
                            while i < end {
                                let c = s.get(i).copied().unwrap_or(0);
                                i = i.saturating_add(1);
                                if c == b'}' {
                                    break;
                                }
                            }
                            continue;
                        }
                    }
                    continue;
                }
            }
            if ch == b'{' || ch == b'}' {
                if recurse_lvl == 0 {
                    if i < end && s.get(i) == Some(&ch) {
                        *pos = i.saturating_add(1);
                        result = 1;
                        lit_end = Some(i);
                        break;
                    }
                    if ch == b'}' {
                        *pos = i.saturating_sub(1);
                        self.raise_syntax("f-string: single '}' is not allowed");
                        return None;
                    }
                }
                i = i.saturating_sub(1);
                break;
            }
        }
        let lit_end = match lit_end {
            Some(e) => e,
            None => {
                *pos = i;
                i
            }
        };
        let mut literal = None;
        if literal_start != lit_end {
            let piece = s.get(literal_start..lit_end).unwrap_or(&[]);
            if raw {
                literal = Some(String::from_utf8_lossy(piece).into_owned());
            } else {
                match decode_unicode_with_escapes(piece) {
                    Ok(l) => literal = Some(l),
                    Err(e) => {
                        self.tok.err = Some(e);
                        return None;
                    }
                }
            }
        }
        Some((result, literal))
    }

    /// `fstring_find_expr`: `(expr_text, FormattedValue)`.
    #[expect(clippy::too_many_arguments, reason = "mirrors the C function's parameters")]
    fn fstring_find_expr(
        &mut self,
        s: &[u8],
        pos: &mut usize,
        end: usize,
        raw: bool,
        recurse_lvl: u32,
        first: usize,
        t: usize,
        last: usize,
    ) -> Option<(Option<String>, E)> {
        if recurse_lvl >= 2 {
            self.raise_syntax("f-string: expressions nested too deeply");
            return None;
        }
        *pos = pos.saturating_add(1);
        let expr_start = *pos;
        let mut quote_char = 0u8;
        let mut string_type = 0u8;
        let mut parenstack: Vec<u8> = Vec::new();
        let at = |i: usize| s.get(i).copied().unwrap_or(0);
        while *pos < end {
            let ch = at(*pos);
            if ch == b'\\' {
                self.raise_syntax("f-string expression part cannot include a backslash");
                return None;
            }
            if quote_char != 0 {
                if ch == quote_char {
                    if string_type == 3 {
                        if pos.saturating_add(2) < end && at(pos.saturating_add(1)) == ch && at(pos.saturating_add(2)) == ch {
                            *pos = pos.saturating_add(3);
                            string_type = 0;
                            quote_char = 0;
                            continue;
                        }
                    } else {
                        quote_char = 0;
                        string_type = 0;
                        *pos = pos.saturating_add(1);
                        continue;
                    }
                }
            } else if ch == b'\'' || ch == b'"' {
                if pos.saturating_add(2) < end && at(pos.saturating_add(1)) == ch && at(pos.saturating_add(2)) == ch {
                    string_type = 3;
                    *pos = pos.saturating_add(2);
                } else {
                    string_type = 1;
                }
                quote_char = ch;
            } else if ch == b'[' || ch == b'{' || ch == b'(' {
                if parenstack.len() >= MAXLEVEL {
                    self.raise_syntax("f-string: too many nested parenthesis");
                    return None;
                }
                parenstack.push(ch);
            } else if ch == b'#' {
                self.raise_syntax("f-string expression part cannot include '#'");
                return None;
            } else if parenstack.is_empty() && matches!(ch, b'!' | b':' | b'}' | b'=' | b'>' | b'<') {
                if pos.saturating_add(1) < end {
                    let next = at(pos.saturating_add(1));
                    if (ch == b'!' && next == b'=') || (ch == b'=' && next == b'=') || (ch == b'<' && next == b'=') || (ch == b'>' && next == b'=') {
                        *pos = pos.saturating_add(2);
                        continue;
                    }
                }
                if ch == b'>' || ch == b'<' {
                    *pos = pos.saturating_add(1);
                    continue;
                }
                break;
            } else if ch == b']' || ch == b'}' || ch == b')' {
                let Some(opening) = parenstack.pop() else {
                    self.raise_syntax(&format!("f-string: unmatched '{}'", char::from(ch)));
                    return None;
                };
                let ok = (opening == b'(' && ch == b')') || (opening == b'[' && ch == b']') || (opening == b'{' && ch == b'}');
                if !ok {
                    self.raise_syntax(&format!(
                        "f-string: closing parenthesis '{}' does not match opening parenthesis '{}'",
                        char::from(ch),
                        char::from(opening)
                    ));
                    return None;
                }
            }
            *pos = pos.saturating_add(1);
        }
        let expr_end = *pos;
        if quote_char != 0 {
            self.raise_syntax("f-string: unterminated string");
            return None;
        }
        if let Some(&opening) = parenstack.last() {
            self.raise_syntax(&format!("f-string: unmatched '{}'", char::from(opening)));
            return None;
        }
        let unexpected_end = |p: &mut Self| {
            p.raise_syntax("f-string: expecting '}'");
        };
        if *pos >= end {
            unexpected_end(self);
            return None;
        }
        let simple = self.fstring_compile_expr(s, expr_start, expr_end, t)?;
        let mut expr_text = None;
        if at(*pos) == b'=' {
            *pos = pos.saturating_add(1);
            while matches!(at(*pos), b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
                *pos = pos.saturating_add(1);
            }
            if *pos >= end {
                unexpected_end(self);
                return None;
            }
            expr_text = Some(String::from_utf8_lossy(s.get(expr_start..*pos).unwrap_or(&[])).into_owned());
        }
        if at(*pos) == b'!' {
            *pos = pos.saturating_add(1);
            if *pos >= end {
                unexpected_end(self);
                return None;
            }
            let conversion = at(*pos);
            *pos = pos.saturating_add(1);
            if !matches!(conversion, b's' | b'r' | b'a') {
                self.raise_syntax("f-string: invalid conversion character: expected 's', 'r', or 'a'");
                return None;
            }
        }
        if *pos >= end {
            unexpected_end(self);
            return None;
        }
        if at(*pos) == b':' {
            *pos = pos.saturating_add(1);
            if *pos >= end {
                unexpected_end(self);
                return None;
            }
            // fstring_parse(..., recurse_lvl + 1, ...): Finish(state, t, t).
            let mut spec = FState::default();
            self.fstring_concat(&mut spec, s, pos, end, raw, recurse_lvl.saturating_add(1), first, t, last)?;
        }
        if *pos >= end || at(*pos) != b'}' {
            unexpected_end(self);
            return None;
        }
        *pos = pos.saturating_add(1);
        let (ft, lt) = (self.token_loc(first), self.token_loc(last));
        let _ = simple;
        let node = Arc::new(Expr {
            kind: ExprKind::FormattedValue,
            lineno: ft.lineno,
            col_offset: ft.col,
            end_lineno: lt.end_lineno,
            end_col_offset: lt.end_col,
        });
        Some((expr_text, node))
    }

    /// `fstring_compile_expr`: parse `(expr)` with a sub-parser in f-string mode.
    fn fstring_compile_expr(&mut self, s: &[u8], expr_start: usize, expr_end: usize, t: usize) -> Option<E> {
        let body = s.get(expr_start..expr_end).unwrap_or(&[]);
        if body.iter().all(|&c| matches!(c, b' ' | b'\t' | b'\n' | 0x0c)) {
            let end_ch = s.get(expr_end).copied().unwrap_or(0);
            if matches!(end_ch, b'!' | b':' | b'=') {
                self.raise_syntax(&format!("f-string: expression required before '{}'", char::from(end_ch)));
            } else {
                self.raise_syntax("f-string: empty expression not allowed");
            }
            return None;
        }
        // fstring_find_expr_location(t, expr_start - 1, ...)
        let brace = expr_start.saturating_sub(1);
        let mut lines: i64 = 0;
        let mut cols: i64 = 0;
        let mut newline_after_brace = true;
        let mut k = brace.saturating_add(1);
        loop {
            match s.get(k) {
                Some(b'}') | Some(b'\n') => break,
                Some(&c) if c == b' ' || c == b'\t' || c == 0x0c => k = k.saturating_add(1),
                // CATCH-ALL: any other character (or the end) means no newline follows.
                _ => {
                    newline_after_brace = false;
                    break;
                }
            }
        }
        if !newline_after_brace {
            let mut st = brace;
            while st > 0 && s.get(st) != Some(&b'\n') {
                st = st.saturating_sub(1);
            }
            cols = cols.saturating_add(i64::try_from(brace.saturating_sub(st)).unwrap_or(0));
            if s.get(st) == Some(&b'\n') {
                cols = cols.saturating_sub(1);
            }
        }
        lines = lines.saturating_add(i64::try_from(s.get(..brace).unwrap_or(&[]).iter().filter(|&&c| c == b'\n').count()).unwrap_or(0));

        let mut text = String::with_capacity(body.len().saturating_add(2));
        text.push('(');
        text.push_str(&String::from_utf8_lossy(body));
        text.push(')');
        let tl = self.token_loc(t);
        let mut tok = Tok::new(&text, true);
        tok.lineno = tl.lineno.saturating_add(lines).saturating_sub(1);
        let mut p2 = Parser::new(tok, true);
        p2.starting_lineno = tl.lineno.saturating_add(lines);
        p2.starting_col_offset = if lines != 0 { cols } else { tl.col.saturating_add(cols) };
        let r = p2.run(fstring);
        self.tok.warnings.append(&mut p2.tok.warnings);
        match r {
            Ok(e) => Some(e),
            Err(err) => {
                self.tok.err = Some(err);
                None
            }
        }
    }
}
