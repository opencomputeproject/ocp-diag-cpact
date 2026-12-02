// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11.9 `Parser/tokenizer.c` for string input (`_PyTokenizer_FromUTF8`, and
//! `_PyTokenizer_FromString` for f-string expressions): token boundaries, line/column
//! bookkeeping (`tok->buf`, `line_start`, `multi_line_start`), indentation, parentheses
//! nesting (`MAXLEVEL` 200), numeric literal validation (`verify_end_of_number` and its
//! `SyntaxWarning`), string literal scanning, identifier validation (PEP 3131) and every
//! tokenizer `SyntaxError` text and location.
//!
//! The source never contains NUL (rejected before parsing) and is valid UTF-8.

use cpact_pyshim::py_exception::SyntaxErrorArgs;
use cpact_pyshim::py_str::{is_printable, is_xid_continue, is_xid_start};

pub(crate) const EOF: i32 = -1;

// Token types (`Grammar/Tokens`, `Parser/parser.c` keywords).
pub(crate) const ENDMARKER: u16 = 0;
pub(crate) const NAME: u16 = 1;
pub(crate) const NUMBER: u16 = 2;
pub(crate) const STRING: u16 = 3;
pub(crate) const NEWLINE: u16 = 4;
pub(crate) const INDENT: u16 = 5;
pub(crate) const DEDENT: u16 = 6;
pub(crate) const LPAR: u16 = 7;
pub(crate) const RPAR: u16 = 8;
pub(crate) const LSQB: u16 = 9;
pub(crate) const RSQB: u16 = 10;
pub(crate) const COLON: u16 = 11;
pub(crate) const COMMA: u16 = 12;
pub(crate) const SEMI: u16 = 13;
pub(crate) const PLUS: u16 = 14;
pub(crate) const MINUS: u16 = 15;
pub(crate) const STAR: u16 = 16;
pub(crate) const SLASH: u16 = 17;
pub(crate) const VBAR: u16 = 18;
pub(crate) const AMPER: u16 = 19;
pub(crate) const LESS: u16 = 20;
pub(crate) const GREATER: u16 = 21;
pub(crate) const EQUAL: u16 = 22;
pub(crate) const DOT: u16 = 23;
pub(crate) const PERCENT: u16 = 24;
pub(crate) const LBRACE: u16 = 25;
pub(crate) const RBRACE: u16 = 26;
pub(crate) const EQEQUAL: u16 = 27;
pub(crate) const NOTEQUAL: u16 = 28;
pub(crate) const LESSEQUAL: u16 = 29;
pub(crate) const GREATEREQUAL: u16 = 30;
pub(crate) const TILDE: u16 = 31;
pub(crate) const CIRCUMFLEX: u16 = 32;
pub(crate) const LEFTSHIFT: u16 = 33;
pub(crate) const RIGHTSHIFT: u16 = 34;
pub(crate) const DOUBLESTAR: u16 = 35;
pub(crate) const PLUSEQUAL: u16 = 36;
pub(crate) const MINEQUAL: u16 = 37;
pub(crate) const STAREQUAL: u16 = 38;
pub(crate) const SLASHEQUAL: u16 = 39;
pub(crate) const PERCENTEQUAL: u16 = 40;
pub(crate) const AMPEREQUAL: u16 = 41;
pub(crate) const VBAREQUAL: u16 = 42;
pub(crate) const CIRCUMFLEXEQUAL: u16 = 43;
pub(crate) const LEFTSHIFTEQUAL: u16 = 44;
pub(crate) const RIGHTSHIFTEQUAL: u16 = 45;
pub(crate) const DOUBLESTAREQUAL: u16 = 46;
pub(crate) const DOUBLESLASH: u16 = 47;
pub(crate) const DOUBLESLASHEQUAL: u16 = 48;
pub(crate) const AT: u16 = 49;
pub(crate) const ATEQUAL: u16 = 50;
pub(crate) const RARROW: u16 = 51;
pub(crate) const ELLIPSIS: u16 = 52;
pub(crate) const COLONEQUAL: u16 = 53;
pub(crate) const OP: u16 = 54;
pub(crate) const AWAIT: u16 = 55;
pub(crate) const ASYNC: u16 = 56;
pub(crate) const ERRORTOKEN: u16 = 60;

pub(crate) const KW_IF: u16 = 639;
pub(crate) const KW_AS: u16 = 637;
pub(crate) const KW_IN: u16 = 648;
pub(crate) const KW_OR: u16 = 574;
pub(crate) const KW_IS: u16 = 582;
pub(crate) const KW_DEL: u16 = 603;
pub(crate) const KW_DEF: u16 = 649;
pub(crate) const KW_FOR: u16 = 647;
pub(crate) const KW_TRY: u16 = 621;
pub(crate) const KW_AND: u16 = 575;
pub(crate) const KW_NOT: u16 = 581;
pub(crate) const KW_FROM: u16 = 572;
pub(crate) const KW_PASS: u16 = 504;
pub(crate) const KW_WITH: u16 = 612;
pub(crate) const KW_ELIF: u16 = 641;
pub(crate) const KW_ELSE: u16 = 642;
pub(crate) const KW_NONE: u16 = 601;
pub(crate) const KW_TRUE: u16 = 600;
pub(crate) const KW_RAISE: u16 = 522;
pub(crate) const KW_YIELD: u16 = 573;
pub(crate) const KW_BREAK: u16 = 508;
pub(crate) const KW_CLASS: u16 = 651;
pub(crate) const KW_WHILE: u16 = 644;
pub(crate) const KW_FALSE: u16 = 602;
pub(crate) const KW_RETURN: u16 = 519;
pub(crate) const KW_IMPORT: u16 = 531;
pub(crate) const KW_ASSERT: u16 = 526;
pub(crate) const KW_GLOBAL: u16 = 523;
pub(crate) const KW_EXCEPT: u16 = 634;
pub(crate) const KW_LAMBDA: u16 = 586;
pub(crate) const KW_FINALLY: u16 = 630;
pub(crate) const KW_CONTINUE: u16 = 509;
pub(crate) const KW_NONLOCAL: u16 = 524;

/// `_get_keyword_or_name_type`.
pub(crate) fn keyword_type(name: &[u8]) -> u16 {
    match name {
        b"if" => KW_IF,
        b"as" => KW_AS,
        b"in" => KW_IN,
        b"or" => KW_OR,
        b"is" => KW_IS,
        b"del" => KW_DEL,
        b"def" => KW_DEF,
        b"for" => KW_FOR,
        b"try" => KW_TRY,
        b"and" => KW_AND,
        b"not" => KW_NOT,
        b"from" => KW_FROM,
        b"pass" => KW_PASS,
        b"with" => KW_WITH,
        b"elif" => KW_ELIF,
        b"else" => KW_ELSE,
        b"None" => KW_NONE,
        b"True" => KW_TRUE,
        b"raise" => KW_RAISE,
        b"yield" => KW_YIELD,
        b"break" => KW_BREAK,
        b"class" => KW_CLASS,
        b"while" => KW_WHILE,
        b"False" => KW_FALSE,
        b"return" => KW_RETURN,
        b"import" => KW_IMPORT,
        b"assert" => KW_ASSERT,
        b"global" => KW_GLOBAL,
        b"except" => KW_EXCEPT,
        b"lambda" => KW_LAMBDA,
        b"finally" => KW_FINALLY,
        b"continue" => KW_CONTINUE,
        b"nonlocal" => KW_NONLOCAL,
        // CATCH-ALL: any other identifier is a NAME.
        _ => NAME,
    }
}

const MAXINDENT: usize = 100;
const MAXLEVEL: usize = 200;
const TABSIZE: i64 = 8;

/// `tok->done`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Done {
    Ok,
    Eof,
    Error,
    TabSpace,
    Dedent,
    TooDeep,
    LineCont,
    Eofs,
    Eols,
}

/// A raised Python exception (the thread's error indicator shared by tokenizer and parser).
#[derive(Clone, Debug)]
pub(crate) enum PyErr {
    /// `SyntaxError` and subclasses (`class` is `SyntaxError`, `IndentationError`, `TabError`).
    Syntax { class: &'static str, args: Box<SyntaxErrorArgs> },
    NoMemory,
    /// `UnicodeDecodeError` (string literal escapes): `str(e)`.
    Unicode(String),
    /// `ValueError` (bytes literal escapes): `str(e)`.
    Value(String),
    /// Any other internal failure (`SystemError`).
    System(String),
}

pub(crate) const FILENAME: &str = "<unknown>";

pub(crate) fn decode_replace(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub(crate) fn char_len(b: &[u8]) -> i64 {
    i64::try_from(String::from_utf8_lossy(b).chars().count()).unwrap_or(i64::MAX)
}

pub(crate) struct Tok {
    /// `tok->str`: the translated source.
    pub(crate) src: Vec<u8>,
    pub(crate) cur: usize,
    pub(crate) inp: usize,
    /// `tok->buf`.
    pub(crate) buf: usize,
    pub(crate) line_start: usize,
    pub(crate) start: Option<usize>,
    pub(crate) lineno: i64,
    pub(crate) first_lineno: i64,
    pub(crate) multi_line_start: usize,
    pub(crate) done: Done,
    atbol: bool,
    pendin: i64,
    indent: usize,
    indstack: Vec<i64>,
    altindstack: Vec<i64>,
    pub(crate) level: usize,
    pub(crate) parenstack: Vec<u8>,
    pub(crate) parenlinenostack: Vec<i64>,
    pub(crate) parencolstack: Vec<i64>,
    /// The thread's current exception (`PyErr_Occurred()`).
    pub(crate) err: Option<PyErr>,
    /// `SyntaxWarning`s issued (`(message, lineno)`), in order.
    pub(crate) warnings: Vec<(String, i64)>,
}

/// `translate_newlines`: `\r\n` and `\r` become `\n`; `exec_input` appends a final newline.
fn translate_newlines(s: &str, exec_input: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len().saturating_add(1));
    let mut skip_next_lf = false;
    for &c in s.as_bytes() {
        if skip_next_lf {
            skip_next_lf = false;
            if c == b'\n' {
                continue;
            }
        }
        if c == b'\r' {
            skip_next_lf = true;
            out.push(b'\n');
        } else {
            out.push(c);
        }
    }
    if exec_input && out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
    out
}

fn is_potential_identifier_start(c: i32) -> bool {
    (i32::from(b'a')..=i32::from(b'z')).contains(&c)
        || (i32::from(b'A')..=i32::from(b'Z')).contains(&c)
        || c == i32::from(b'_')
        || c >= 128
}

fn is_potential_identifier_char(c: i32) -> bool {
    is_potential_identifier_start(c) || (i32::from(b'0')..=i32::from(b'9')).contains(&c)
}

fn isdigit(c: i32) -> bool {
    (i32::from(b'0')..=i32::from(b'9')).contains(&c)
}

fn isxdigit(c: i32) -> bool {
    isdigit(c) || (i32::from(b'a')..=i32::from(b'f')).contains(&c) || (i32::from(b'A')..=i32::from(b'F')).contains(&c)
}

fn is(c: i32, b: u8) -> bool {
    c == i32::from(b)
}

fn ch(c: i32) -> char {
    u8::try_from(c).map(char::from).unwrap_or('\u{fffd}')
}

/// `PyToken_OneChar`.
fn one_char(c: i32) -> u16 {
    match u8::try_from(c).unwrap_or(0) {
        b'%' => PERCENT,
        b'&' => AMPER,
        b'(' => LPAR,
        b')' => RPAR,
        b'*' => STAR,
        b'+' => PLUS,
        b',' => COMMA,
        b'-' => MINUS,
        b'.' => DOT,
        b'/' => SLASH,
        b':' => COLON,
        b';' => SEMI,
        b'<' => LESS,
        b'=' => EQUAL,
        b'>' => GREATER,
        b'@' => AT,
        b'[' => LSQB,
        b']' => RSQB,
        b'^' => CIRCUMFLEX,
        b'{' => LBRACE,
        b'|' => VBAR,
        b'}' => RBRACE,
        b'~' => TILDE,
        // CATCH-ALL: any other character is a generic OP.
        _ => OP,
    }
}

/// `PyToken_TwoChars`.
fn two_chars(c1: i32, c2: i32) -> u16 {
    let pair = (u8::try_from(c1).unwrap_or(0), u8::try_from(c2).unwrap_or(0));
    match pair {
        (b'!', b'=') | (b'<', b'>') => NOTEQUAL,
        (b'%', b'=') => PERCENTEQUAL,
        (b'&', b'=') => AMPEREQUAL,
        (b'*', b'*') => DOUBLESTAR,
        (b'*', b'=') => STAREQUAL,
        (b'+', b'=') => PLUSEQUAL,
        (b'-', b'=') => MINEQUAL,
        (b'-', b'>') => RARROW,
        (b'/', b'/') => DOUBLESLASH,
        (b'/', b'=') => SLASHEQUAL,
        (b':', b'=') => COLONEQUAL,
        (b'<', b'<') => LEFTSHIFT,
        (b'<', b'=') => LESSEQUAL,
        (b'=', b'=') => EQEQUAL,
        (b'>', b'=') => GREATEREQUAL,
        (b'>', b'>') => RIGHTSHIFT,
        (b'@', b'=') => ATEQUAL,
        (b'^', b'=') => CIRCUMFLEXEQUAL,
        (b'|', b'=') => VBAREQUAL,
        // CATCH-ALL: not a two-character token.
        _ => OP,
    }
}

/// `PyToken_ThreeChars`.
fn three_chars(c1: i32, c2: i32, c3: i32) -> u16 {
    let t = (u8::try_from(c1).unwrap_or(0), u8::try_from(c2).unwrap_or(0), u8::try_from(c3).unwrap_or(0));
    match t {
        (b'*', b'*', b'=') => DOUBLESTAREQUAL,
        (b'.', b'.', b'.') => ELLIPSIS,
        (b'/', b'/', b'=') => DOUBLESLASHEQUAL,
        (b'<', b'<', b'=') => LEFTSHIFTEQUAL,
        (b'>', b'>', b'=') => RIGHTSHIFTEQUAL,
        // CATCH-ALL: not a three-character token.
        _ => OP,
    }
}

/// A token as `_PyTokenizer_Get` returns it.
pub(crate) struct RawTok {
    pub(crate) kind: u16,
    pub(crate) start: Option<usize>,
    pub(crate) end: Option<usize>,
}

impl RawTok {
    fn bare(kind: u16) -> Self {
        Self { kind, start: None, end: None }
    }
}

enum NumStage {
    Fraction,
    AfterFraction,
    Exponent,
    Imaginary,
}

impl Tok {
    /// `_PyTokenizer_FromUTF8(str, exec_input=0)` / `_PyTokenizer_FromString(str, 1)`.
    pub(crate) fn new(source: &str, exec_input: bool) -> Self {
        Self {
            src: translate_newlines(source, exec_input),
            cur: 0,
            inp: 0,
            buf: 0,
            line_start: 0,
            start: None,
            lineno: 0,
            first_lineno: 0,
            multi_line_start: 0,
            done: Done::Ok,
            atbol: true,
            pendin: 0,
            indent: 0,
            indstack: vec![0; MAXINDENT],
            altindstack: vec![0; MAXINDENT],
            level: 0,
            parenstack: vec![0; MAXLEVEL],
            parenlinenostack: vec![0; MAXLEVEL],
            parencolstack: vec![0; MAXLEVEL],
            err: None,
            warnings: Vec::new(),
        }
    }

    pub(crate) fn byte(&self, i: usize) -> Option<u8> {
        self.src.get(i).copied()
    }

    pub(crate) fn slice(&self, a: usize, b: usize) -> &[u8] {
        self.src.get(a..b).unwrap_or(&[])
    }

    /// `tok_underflow_string`.
    fn underflow(&mut self) -> bool {
        let tail = self.src.get(self.inp..).unwrap_or(&[]);
        let end = match tail.iter().position(|&b| b == b'\n') {
            Some(i) => self.inp.saturating_add(i).saturating_add(1),
            None => {
                let e = self.src.len();
                if e == self.inp {
                    self.done = Done::Eof;
                    return false;
                }
                e
            }
        };
        if self.start.is_none() {
            self.buf = self.cur;
        }
        self.line_start = self.cur;
        self.lineno = self.lineno.saturating_add(1);
        self.inp = end;
        true
    }

    /// `tok_nextc`.
    pub(crate) fn nextc(&mut self) -> i32 {
        loop {
            if self.cur != self.inp {
                let c = self.byte(self.cur).map_or(EOF, i32::from);
                self.cur = self.cur.saturating_add(1);
                return c;
            }
            if self.done != Done::Ok {
                return EOF;
            }
            if !self.underflow() {
                self.cur = self.inp;
                return EOF;
            }
            self.line_start = self.cur;
        }
    }

    /// `tok_backup`.
    pub(crate) fn backup(&mut self, c: i32) {
        if c != EOF {
            self.cur = self.cur.saturating_sub(1);
        }
    }

    fn line_len_from(&self, start: usize) -> usize {
        self.src.get(start..).unwrap_or(&[]).iter().position(|&b| b == b'\n').unwrap_or_else(|| self.src.len().saturating_sub(start))
    }

    /// `_syntaxerror_range`.
    fn syntaxerror_range(&mut self, msg: String, col_offset: i64, end_col_offset: i64) -> u16 {
        let upto = self.slice(self.line_start, self.cur).to_vec();
        let col = if col_offset == -1 { char_len(&upto) } else { col_offset };
        let end_col = if end_col_offset == -1 { col } else { end_col_offset };
        let line_len = self.line_len_from(self.line_start);
        let text = decode_replace(self.slice(self.line_start, self.line_start.saturating_add(line_len)));
        self.err = Some(PyErr::Syntax {
            class: "SyntaxError",
            args: Box::new(SyntaxErrorArgs {
                msg,
                filename: Some(FILENAME.to_owned()),
                lineno: Some(self.lineno),
                offset: Some(col),
                text: Some(text),
                end_lineno: Some(self.lineno),
                end_offset: Some(end_col),
            }),
        });
        self.done = Done::Error;
        ERRORTOKEN
    }

    fn syntaxerror(&mut self, msg: impl Into<String>) -> u16 {
        self.syntaxerror_range(msg.into(), -1, -1)
    }

    fn indenterror(&mut self) -> u16 {
        self.done = Done::TabSpace;
        self.cur = self.inp;
        ERRORTOKEN
    }

    /// `parser_warn(tok, PyExc_SyntaxWarning, ...)` under the default filters.
    fn warn(&mut self, msg: String) {
        self.warnings.push((msg, self.lineno));
    }

    /// `lookahead`.
    fn lookahead(&mut self, test: &[u8]) -> bool {
        let mut n = 0usize;
        loop {
            let c = self.nextc();
            let res = match test.get(n) {
                None => !is_potential_identifier_char(c),
                Some(&want) if is(c, want) => {
                    n = n.saturating_add(1);
                    continue;
                }
                Some(_) => false,
            };
            self.backup(c);
            while n > 0 {
                n = n.saturating_sub(1);
                self.backup(test.get(n).map_or(EOF, |&b| i32::from(b)));
            }
            return res;
        }
    }

    /// `verify_end_of_number`.
    fn verify_end_of_number(&mut self, c: i32, kind: &str) -> bool {
        let r = if is(c, b'a') {
            self.lookahead(b"nd")
        } else if is(c, b'e') {
            self.lookahead(b"lse")
        } else if is(c, b'f') {
            self.lookahead(b"or")
        } else if is(c, b'i') {
            let c2 = self.nextc();
            let r = is(c2, b'f') || is(c2, b'n') || is(c2, b's');
            self.backup(c2);
            r
        } else if is(c, b'o') {
            self.lookahead(b"r")
        } else if is(c, b'n') {
            self.lookahead(b"ot")
        } else {
            false
        };
        if r {
            self.backup(c);
            self.warn(format!("invalid {kind} literal"));
            self.nextc();
        } else if c < 128 && is_potential_identifier_char(c) {
            self.backup(c);
            self.syntaxerror(format!("invalid {kind} literal"));
            return false;
        }
        true
    }

    /// `verify_identifier`.
    fn verify_identifier(&mut self) -> bool {
        let start = self.start.unwrap_or(self.cur);
        let s = String::from_utf8_lossy(self.slice(start, self.cur)).into_owned();
        let mut invalid = None;
        for (i, c) in s.chars().enumerate() {
            let ok = if i == 0 { is_xid_start(c) || c == '_' } else { is_xid_continue(c) };
            if !ok {
                invalid = Some((i, c));
                break;
            }
        }
        let Some((i, c)) = invalid else { return true };
        let len = s.chars().count();
        if i.saturating_add(1) < len {
            let prefix: String = s.chars().take(i.saturating_add(1)).collect();
            self.cur = start.saturating_add(prefix.len());
        }
        let hex = format!("{:04X}", u32::from(c));
        if is_printable(c) {
            self.syntaxerror(format!("invalid character '{c}' (U+{hex})"));
        } else {
            self.syntaxerror(format!("invalid non-printable character U+{hex}"));
        }
        false
    }

    /// `tok_decimal_tail`; `0` on error.
    fn decimal_tail(&mut self) -> i32 {
        loop {
            let mut c;
            loop {
                c = self.nextc();
                if !isdigit(c) {
                    break;
                }
            }
            if !is(c, b'_') {
                return c;
            }
            c = self.nextc();
            if !isdigit(c) {
                self.backup(c);
                self.syntaxerror("invalid decimal literal");
                return 0;
            }
        }
    }

    /// `tok_continuation_line`; `-1` on error.
    fn continuation_line(&mut self) -> i32 {
        let c = self.nextc();
        if !is(c, b'\n') {
            self.done = Done::LineCont;
            return -1;
        }
        let c = self.nextc();
        if c == EOF {
            self.done = Done::Eof;
            self.cur = self.inp;
            return -1;
        }
        self.backup(c);
        c
    }

    fn tok(&self, kind: u16) -> RawTok {
        RawTok { kind, start: self.start, end: Some(self.cur) }
    }

    /// `_PyTokenizer_Get` (`tok_get`).
    pub(crate) fn get(&mut self) -> RawTok {
        let mut blankline;
        'nextline: loop {
            self.start = None;
            blankline = false;
            if self.atbol {
                let mut col: i64 = 0;
                let mut altcol: i64 = 0;
                self.atbol = false;
                let mut cont_line_col: i64 = 0;
                let mut c;
                loop {
                    c = self.nextc();
                    if is(c, b' ') {
                        col = col.saturating_add(1);
                        altcol = altcol.saturating_add(1);
                    } else if is(c, b'\t') {
                        col = (col / TABSIZE).saturating_add(1).saturating_mul(TABSIZE);
                        altcol = altcol.saturating_add(1);
                    } else if is(c, 0x0c) {
                        col = 0;
                        altcol = 0;
                    } else if is(c, b'\\') {
                        cont_line_col = if cont_line_col != 0 { cont_line_col } else { col };
                        c = self.continuation_line();
                        if c == -1 {
                            return RawTok::bare(ERRORTOKEN);
                        }
                    } else {
                        break;
                    }
                }
                self.backup(c);
                if is(c, b'#') || is(c, b'\n') {
                    blankline = true;
                }
                if !blankline && self.level == 0 {
                    if cont_line_col != 0 {
                        col = cont_line_col;
                        altcol = cont_line_col;
                    }
                    let top = self.indstack.get(self.indent).copied().unwrap_or(0);
                    let alttop = self.altindstack.get(self.indent).copied().unwrap_or(0);
                    if col == top {
                        if altcol != alttop {
                            return RawTok::bare(self.indenterror());
                        }
                    } else if col > top {
                        if self.indent.saturating_add(1) >= MAXINDENT {
                            self.done = Done::TooDeep;
                            self.cur = self.inp;
                            return RawTok::bare(ERRORTOKEN);
                        }
                        if altcol <= alttop {
                            return RawTok::bare(self.indenterror());
                        }
                        self.pendin = self.pendin.saturating_add(1);
                        self.indent = self.indent.saturating_add(1);
                        if let Some(s) = self.indstack.get_mut(self.indent) {
                            *s = col;
                        }
                        if let Some(s) = self.altindstack.get_mut(self.indent) {
                            *s = altcol;
                        }
                    } else {
                        while self.indent > 0 && col < self.indstack.get(self.indent).copied().unwrap_or(0) {
                            self.pendin = self.pendin.saturating_sub(1);
                            self.indent = self.indent.saturating_sub(1);
                        }
                        if col != self.indstack.get(self.indent).copied().unwrap_or(0) {
                            self.done = Done::Dedent;
                            self.cur = self.inp;
                            return RawTok::bare(ERRORTOKEN);
                        }
                        if altcol != self.altindstack.get(self.indent).copied().unwrap_or(0) {
                            return RawTok::bare(self.indenterror());
                        }
                    }
                }
            }

            self.start = Some(self.cur);
            if self.pendin != 0 {
                if self.pendin < 0 {
                    self.pendin = self.pendin.saturating_add(1);
                    return RawTok::bare(DEDENT);
                }
                self.pendin = self.pendin.saturating_sub(1);
                return RawTok::bare(INDENT);
            }

            // Peek ahead (the async-def bookkeeping that follows is inactive without
            // `async_hacks`).
            let c = self.nextc();
            self.backup(c);

            'again: loop {
                self.start = None;
                let mut c;
                loop {
                    c = self.nextc();
                    if !(is(c, b' ') || is(c, b'\t') || is(c, 0x0c)) {
                        break;
                    }
                }
                self.start = self.cur.checked_sub(1);

                if is(c, b'#') {
                    while c != EOF && !is(c, b'\n') {
                        c = self.nextc();
                    }
                }

                if c == EOF {
                    if self.level > 0 {
                        return RawTok::bare(ERRORTOKEN);
                    }
                    return RawTok::bare(if self.done == Done::Eof { ENDMARKER } else { ERRORTOKEN });
                }

                if is_potential_identifier_start(c) {
                    let (mut saw_b, mut saw_r, mut saw_u, mut saw_f) = (false, false, false, false);
                    loop {
                        if !(saw_b || saw_u || saw_f) && (is(c, b'b') || is(c, b'B')) {
                            saw_b = true;
                        } else if !(saw_b || saw_u || saw_r || saw_f) && (is(c, b'u') || is(c, b'U')) {
                            saw_u = true;
                        } else if !(saw_r || saw_u) && (is(c, b'r') || is(c, b'R')) {
                            saw_r = true;
                        } else if !(saw_f || saw_b || saw_u) && (is(c, b'f') || is(c, b'F')) {
                            saw_f = true;
                        } else {
                            break;
                        }
                        c = self.nextc();
                        if is(c, b'"') || is(c, b'\'') {
                            return self.string(c);
                        }
                    }
                    let mut nonascii = false;
                    while is_potential_identifier_char(c) {
                        if c >= 128 {
                            nonascii = true;
                        }
                        c = self.nextc();
                    }
                    self.backup(c);
                    if nonascii && !self.verify_identifier() {
                        return RawTok::bare(ERRORTOKEN);
                    }
                    let tok = self.tok(NAME);
                    let start = self.start.unwrap_or(self.cur);
                    let text = self.slice(start, self.cur);
                    if text == b"async" {
                        return RawTok { kind: ASYNC, ..tok };
                    }
                    if text == b"await" {
                        return RawTok { kind: AWAIT, ..tok };
                    }
                    return tok;
                }

                if is(c, b'\n') {
                    self.atbol = true;
                    if blankline || self.level > 0 {
                        continue 'nextline;
                    }
                    return RawTok { kind: NEWLINE, start: self.start, end: Some(self.cur.saturating_sub(1)) };
                }

                if is(c, b'.') {
                    c = self.nextc();
                    if isdigit(c) {
                        return self.number_from(NumStage::Fraction, c);
                    } else if is(c, b'.') {
                        c = self.nextc();
                        if is(c, b'.') {
                            return self.tok(ELLIPSIS);
                        }
                        self.backup(c);
                        self.backup(i32::from(b'.'));
                    } else {
                        self.backup(c);
                    }
                    return self.tok(DOT);
                }

                if isdigit(c) {
                    return self.number(c);
                }

                if is(c, b'\'') || is(c, b'"') {
                    return self.string(c);
                }

                if is(c, b'\\') {
                    if self.continuation_line() == -1 {
                        return RawTok::bare(ERRORTOKEN);
                    }
                    continue 'again;
                }

                let c2 = self.nextc();
                let token = two_chars(c, c2);
                if token != OP {
                    let c3 = self.nextc();
                    let token3 = three_chars(c, c2, c3);
                    if token3 != OP {
                        return self.tok(token3);
                    }
                    self.backup(c3);
                    return self.tok(token);
                }
                self.backup(c2);

                if is(c, b'(') || is(c, b'[') || is(c, b'{') {
                    if self.level >= MAXLEVEL {
                        return RawTok::bare(self.syntaxerror("too many nested parentheses"));
                    }
                    let col = i64::try_from(self.start.unwrap_or(0).saturating_sub(self.line_start)).unwrap_or(0);
                    if let Some(s) = self.parenstack.get_mut(self.level) {
                        *s = u8::try_from(c).unwrap_or(0);
                    }
                    if let Some(s) = self.parenlinenostack.get_mut(self.level) {
                        *s = self.lineno;
                    }
                    if let Some(s) = self.parencolstack.get_mut(self.level) {
                        *s = col;
                    }
                    self.level = self.level.saturating_add(1);
                } else if is(c, b')') || is(c, b']') || is(c, b'}') {
                    if self.level == 0 {
                        return RawTok::bare(self.syntaxerror(format!("unmatched '{}'", ch(c))));
                    }
                    self.level = self.level.saturating_sub(1);
                    let opening = self.parenstack.get(self.level).copied().unwrap_or(0);
                    let ok = (opening == b'(' && is(c, b')')) || (opening == b'[' && is(c, b']')) || (opening == b'{' && is(c, b'}'));
                    if !ok {
                        let open_line = self.parenlinenostack.get(self.level).copied().unwrap_or(0);
                        let msg = if open_line == self.lineno {
                            format!("closing parenthesis '{}' does not match opening parenthesis '{}'", ch(c), char::from(opening))
                        } else {
                            format!(
                                "closing parenthesis '{}' does not match opening parenthesis '{}' on line {open_line}",
                                ch(c),
                                char::from(opening)
                            )
                        };
                        return RawTok::bare(self.syntaxerror(msg));
                    }
                }

                if !is_printable(ch(c)) {
                    return RawTok::bare(self.syntaxerror(format!("invalid non-printable character U+{c:04X}")));
                }
                return self.tok(one_char(c));
            }
        }
    }

    fn number(&mut self, first: i32) -> RawTok {
        let mut c = first;
        if is(c, b'0') {
            c = self.nextc();
            if is(c, b'x') || is(c, b'X') {
                c = self.nextc();
                loop {
                    if is(c, b'_') {
                        c = self.nextc();
                    }
                    if !isxdigit(c) {
                        self.backup(c);
                        return RawTok::bare(self.syntaxerror("invalid hexadecimal literal"));
                    }
                    loop {
                        c = self.nextc();
                        if !isxdigit(c) {
                            break;
                        }
                    }
                    if !is(c, b'_') {
                        break;
                    }
                }
                if !self.verify_end_of_number(c, "hexadecimal") {
                    return RawTok::bare(ERRORTOKEN);
                }
            } else if is(c, b'o') || is(c, b'O') {
                c = self.nextc();
                loop {
                    if is(c, b'_') {
                        c = self.nextc();
                    }
                    if !(i32::from(b'0')..i32::from(b'8')).contains(&c) {
                        if isdigit(c) {
                            return RawTok::bare(self.syntaxerror(format!("invalid digit '{}' in octal literal", ch(c))));
                        }
                        self.backup(c);
                        return RawTok::bare(self.syntaxerror("invalid octal literal"));
                    }
                    loop {
                        c = self.nextc();
                        if !(i32::from(b'0')..i32::from(b'8')).contains(&c) {
                            break;
                        }
                    }
                    if !is(c, b'_') {
                        break;
                    }
                }
                if isdigit(c) {
                    return RawTok::bare(self.syntaxerror(format!("invalid digit '{}' in octal literal", ch(c))));
                }
                if !self.verify_end_of_number(c, "octal") {
                    return RawTok::bare(ERRORTOKEN);
                }
            } else if is(c, b'b') || is(c, b'B') {
                c = self.nextc();
                loop {
                    if is(c, b'_') {
                        c = self.nextc();
                    }
                    if !(is(c, b'0') || is(c, b'1')) {
                        if isdigit(c) {
                            return RawTok::bare(self.syntaxerror(format!("invalid digit '{}' in binary literal", ch(c))));
                        }
                        self.backup(c);
                        return RawTok::bare(self.syntaxerror("invalid binary literal"));
                    }
                    loop {
                        c = self.nextc();
                        if !(is(c, b'0') || is(c, b'1')) {
                            break;
                        }
                    }
                    if !is(c, b'_') {
                        break;
                    }
                }
                if isdigit(c) {
                    return RawTok::bare(self.syntaxerror(format!("invalid digit '{}' in binary literal", ch(c))));
                }
                if !self.verify_end_of_number(c, "binary") {
                    return RawTok::bare(ERRORTOKEN);
                }
            } else {
                let mut nonzero = false;
                loop {
                    if is(c, b'_') {
                        c = self.nextc();
                        if !isdigit(c) {
                            self.backup(c);
                            return RawTok::bare(self.syntaxerror("invalid decimal literal"));
                        }
                    }
                    if !is(c, b'0') {
                        break;
                    }
                    c = self.nextc();
                }
                let zeros_end = self.cur;
                if isdigit(c) {
                    nonzero = true;
                    c = self.decimal_tail();
                    if c == 0 {
                        return RawTok::bare(ERRORTOKEN);
                    }
                }
                if is(c, b'.') {
                    c = self.nextc();
                    return self.number_from(NumStage::Fraction, c);
                } else if is(c, b'e') || is(c, b'E') {
                    return self.number_from(NumStage::Exponent, c);
                } else if is(c, b'j') || is(c, b'J') {
                    return self.number_from(NumStage::Imaginary, c);
                } else if nonzero {
                    self.backup(c);
                    let start = self.start.unwrap_or(0);
                    let col = i64::try_from(start.saturating_add(1).saturating_sub(self.line_start)).unwrap_or(0);
                    let end = i64::try_from(zeros_end.saturating_sub(self.line_start)).unwrap_or(0);
                    return RawTok::bare(self.syntaxerror_range(
                        "leading zeros in decimal integer literals are not permitted; use an 0o prefix for octal integers"
                            .to_owned(),
                        col,
                        end,
                    ));
                }
                if !self.verify_end_of_number(c, "decimal") {
                    return RawTok::bare(ERRORTOKEN);
                }
            }
        } else {
            c = self.decimal_tail();
            if c == 0 {
                return RawTok::bare(ERRORTOKEN);
            }
            if is(c, b'.') {
                c = self.nextc();
                return self.number_from(NumStage::Fraction, c);
            }
            return self.number_from(NumStage::AfterFraction, c);
        }
        self.backup(c);
        self.tok(NUMBER)
    }

    /// The `fraction:` / `exponent:` / `imaginary:` labels of `tok_get`'s number scanner.
    fn number_from(&mut self, stage: NumStage, first: i32) -> RawTok {
        let mut c = first;
        let mut stage = stage;
        if matches!(stage, NumStage::Fraction) {
            if isdigit(c) {
                c = self.decimal_tail();
                if c == 0 {
                    return RawTok::bare(ERRORTOKEN);
                }
            }
            stage = NumStage::AfterFraction;
        }
        if matches!(stage, NumStage::AfterFraction) && (is(c, b'e') || is(c, b'E')) {
            stage = NumStage::Exponent;
        }
        if matches!(stage, NumStage::Exponent) {
            let e = c;
            c = self.nextc();
            if is(c, b'+') || is(c, b'-') {
                c = self.nextc();
                if !isdigit(c) {
                    self.backup(c);
                    return RawTok::bare(self.syntaxerror("invalid decimal literal"));
                }
            } else if !isdigit(c) {
                self.backup(c);
                if !self.verify_end_of_number(e, "decimal") {
                    return RawTok::bare(ERRORTOKEN);
                }
                self.backup(e);
                return self.tok(NUMBER);
            }
            c = self.decimal_tail();
            if c == 0 {
                return RawTok::bare(ERRORTOKEN);
            }
            stage = NumStage::AfterFraction;
        }
        if matches!(stage, NumStage::Imaginary) || is(c, b'j') || is(c, b'J') {
            c = self.nextc();
            if !self.verify_end_of_number(c, "imaginary") {
                return RawTok::bare(ERRORTOKEN);
            }
        } else if !self.verify_end_of_number(c, "decimal") {
            return RawTok::bare(ERRORTOKEN);
        }
        self.backup(c);
        self.tok(NUMBER)
    }

    /// The `letter_quote:` string scanner of `tok_get`.
    fn string(&mut self, quote: i32) -> RawTok {
        let mut quote_size: u8 = 1;
        let mut end_quote_size: u8 = 0;
        self.first_lineno = self.lineno;
        self.multi_line_start = self.line_start;
        let mut c = self.nextc();
        if c == quote {
            c = self.nextc();
            if c == quote {
                quote_size = 3;
            } else {
                end_quote_size = 1;
            }
        }
        if c != quote {
            self.backup(c);
        }
        while end_quote_size != quote_size {
            c = self.nextc();
            if self.done == Done::Error {
                return RawTok::bare(ERRORTOKEN);
            }
            if c == EOF || (quote_size == 1 && is(c, b'\n')) {
                self.cur = self.start.unwrap_or(0).saturating_add(1);
                self.line_start = self.multi_line_start;
                let start_line = self.lineno;
                self.lineno = self.first_lineno;
                if quote_size == 3 {
                    self.syntaxerror(format!("unterminated triple-quoted string literal (detected at line {start_line})"));
                    if !is(c, b'\n') {
                        self.done = Done::Eofs;
                    }
                } else {
                    self.syntaxerror(format!("unterminated string literal (detected at line {start_line})"));
                    if !is(c, b'\n') {
                        self.done = Done::Eols;
                    }
                }
                return RawTok::bare(ERRORTOKEN);
            }
            if c == quote {
                end_quote_size = end_quote_size.saturating_add(1);
            } else {
                end_quote_size = 0;
                if is(c, b'\\') {
                    self.nextc();
                }
            }
        }
        self.tok(STRING)
    }
}
