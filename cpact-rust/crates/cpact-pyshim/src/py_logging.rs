// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python `logging` (stdlib) for CPACT.
//!
//! **API contract** used by every translated module (do not change signatures):
//! `get_logger(name) -> Logger`; `Logger::{debug, info, warning, error, critical}(msg)`
//! for f-string calls (`logger.info(f"...")`); `Logger::log_args(level, fmt, args)` for
//! `%`-style calls (`logger.info("Recipe Name : %s", name)`). Python logger names are kept
//! (`"test_logger"`, module `__name__`).
//!
//! The implementation behind the contract (handlers, formatters, filters, levels,
//! propagation, `lastResort`) is a port of CPython 3.11 `logging`.
//!
//! Python reference: CPython v3.11.9 `Lib/logging/__init__.py` (line numbers below refer to
//! it) and `Objects/unicodeobject.c` `PyUnicode_Format` for [`percent_format`].
//!
//! Port notes:
//! * Records carry `msg: String` and `args: PyValue` (a tuple, a mapping or `None`, as
//!   `LogRecord.args`). Filters get `&mut LogRecord` and may rewrite `msg`/`args`
//!   (CPACT's `RedactingFilter` does).
//! * Handlers and formatters are traits ([`Handler`], [`Format`]) so `colorlog` and other
//!   writers plug in. Every handler has a re-entrant lock held around `emit`, as in Python.
//! * `pathname`/`filename`/`module`/`lineno` come from the Rust call site (`#[track_caller]`,
//!   like decision D3); `funcName`, `thread` and `threadName` have no Rust equivalent and
//!   are not record attributes (a format using them reports the missing field).
//! * `Formatter.converter` is `time.localtime` ([`crate::py_datetime::localtime`], the host
//!   zone via `chrono::Local`), replaceable with [`set_converter`] as in Python.
//! * Tracebacks print without frames (decision D11); `Call stack:` likewise.
//! * Exceptions Python would let escape a logging call (a `FileHandler` that cannot reopen
//!   its file, a closed `sys.stderr` in `handleError`) are returned by the `try_*` methods;
//!   the contract methods drop them.

use crate::py_fmt;
use crate::py_io::Encoding;
use crate::py_datetime::{self, StructTime, strftime};
use crate::py_exception::{PyException, ToPyException as _};
use crate::py_sys::{self, StreamError, TextIoWrapper, TextStream, WriteMode};
use crate::value::{PyDict, PyKey, PyValue, StrKey};
use std::any::Any;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::thread::ThreadId;

fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read<T: ?Sized>(m: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T: ?Sized>(m: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------
// Levels (logging/__init__.py:89-225)
// ---------------------------------------------------------------------------------------

pub const CRITICAL: i32 = 50;
pub const FATAL: i32 = CRITICAL;
pub const ERROR: i32 = 40;
pub const WARNING: i32 = 30;
pub const WARN: i32 = WARNING;
pub const INFO: i32 = 20;
pub const DEBUG: i32 = 10;
pub const NOTSET: i32 = 0;

/// Standard levels (`logging.DEBUG` ...). Values are Python's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug = 10,
    Info = 20,
    Warning = 30,
    Error = 40,
    Critical = 50,
}

impl Level {
    /// `logging.getLevelName(level)`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
            Self::Critical => "CRITICAL",
        }
    }

    /// The numeric level.
    #[must_use]
    pub fn value(self) -> i32 {
        match self {
            Self::Debug => DEBUG,
            Self::Info => INFO,
            Self::Warning => WARNING,
            Self::Error => ERROR,
            Self::Critical => CRITICAL,
        }
    }
}

impl From<Level> for i32 {
    fn from(l: Level) -> Self {
        l.value()
    }
}

struct LevelNames {
    to_name: HashMap<i32, String>,
    to_level: HashMap<String, i32>,
}

fn level_names() -> &'static Mutex<LevelNames> {
    static NAMES: OnceLock<Mutex<LevelNames>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let to_name = [(CRITICAL, "CRITICAL"), (ERROR, "ERROR"), (WARNING, "WARNING"), (INFO, "INFO"), (DEBUG, "DEBUG"), (NOTSET, "NOTSET")]
            .into_iter()
            .map(|(l, n)| (l, n.to_owned()))
            .collect();
        let to_level = [
            ("CRITICAL", CRITICAL),
            ("FATAL", FATAL),
            ("ERROR", ERROR),
            ("WARN", WARNING),
            ("WARNING", WARNING),
            ("INFO", INFO),
            ("DEBUG", DEBUG),
            ("NOTSET", NOTSET),
        ]
        .into_iter()
        .map(|(n, l)| (n.to_owned(), l))
        .collect();
        Mutex::new(LevelNames { to_name, to_level })
    })
}

/// `logging.getLevelName(level)` for a numeric level (`"Level %s"` when unknown).
#[must_use]
pub fn get_level_name(level: i32) -> String {
    lock(level_names()).to_name.get(&level).cloned().unwrap_or_else(|| format!("Level {level}"))
}

/// `logging.addLevelName(level, levelName)`.
pub fn add_level_name(level: i32, name: &str) {
    let mut names = lock(level_names());
    names.to_name.insert(level, name.to_owned());
    names.to_level.insert(name.to_owned(), level);
}

/// `logging._checkLevel(name)` for a level given as a string.
///
/// # Errors
/// `ValueError: Unknown level: 'X'`.
pub fn check_level_name(name: &str) -> Result<i32, PyException> {
    lock(level_names())
        .to_level
        .get(name)
        .copied()
        .ok_or_else(|| PyException::builtin("ValueError", format!("Unknown level: {}", py_fmt::str_repr(name))))
}

/// `logging.raiseExceptions`.
static RAISE_EXCEPTIONS: AtomicBool = AtomicBool::new(true);

/// `logging.raiseExceptions = value`.
pub fn set_raise_exceptions(value: bool) {
    RAISE_EXCEPTIONS.store(value, Ordering::SeqCst);
}

/// `logging.raiseExceptions`.
#[must_use]
pub fn raise_exceptions() -> bool {
    RAISE_EXCEPTIONS.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------------------
// `str % args` (Objects/unicodeobject.c PyUnicode_Format, CPython 3.11)
// ---------------------------------------------------------------------------------------

/// The right operand of `fmt % args`.
pub enum FormatArgs<'a> {
    /// Any value: a tuple supplies positional arguments, a dict also serves `%(key)s`.
    Value(&'a PyValue),
    /// A mapping that is not a [`PyValue`] (a log record's `__dict__`): `lookup` serves
    /// `%(key)s`, `whole` is the mapping itself when a plain `%s` consumes it.
    Mapping { lookup: &'a dyn Fn(&str) -> Option<PyValue>, whole: &'a dyn Fn() -> PyValue },
}

/// `fmt % args` with Python's semantics and error text.
///
/// # Errors
/// `TypeError` / `ValueError` / `KeyError` / `OverflowError` as CPython raises them.
pub fn percent_format(fmt: &str, args: &PyValue) -> Result<String, PyException> {
    percent_format_args(fmt, &FormatArgs::Value(args))
}

fn type_error(msg: impl Into<String>) -> PyException {
    PyException::builtin("TypeError", msg)
}

fn value_error(msg: impl Into<String>) -> PyException {
    PyException::builtin("ValueError", msg)
}

/// `Py_TYPE(v)->tp_name`.
fn tp_name(v: &PyValue) -> &'static str {
    v.tp_name()
}

/// `ascii(v)`.
fn ascii_repr(v: &PyValue) -> String {
    let r = py_fmt::repr(v);
    let mut out = String::with_capacity(r.len());
    for c in r.chars() {
        let cp = u32::from(c);
        if cp < 0x80 {
            out.push(c);
        } else if cp <= 0xff {
            let _ = write!(out, "\\x{cp:02x}");
        } else if cp <= 0xffff {
            let _ = write!(out, "\\u{cp:04x}");
        } else {
            let _ = write!(out, "\\U{cp:08x}");
        }
    }
    out
}

enum Single<'a> {
    Ref(&'a PyValue),
    Owned(PyValue),
    Whole(&'a dyn Fn() -> PyValue),
}

enum Dict<'a> {
    Py(&'a PyDict),
    /// `list.__getitem__(str)`.
    List,
    Lookup(&'a dyn Fn(&str) -> Option<PyValue>),
}

struct FmtCtx<'a> {
    tuple: Option<&'a [PyValue]>,
    single: Single<'a>,
    arglen: i64,
    argidx: i64,
    dict: Option<Dict<'a>>,
}

impl FmtCtx<'_> {
    /// `unicode_format_getnextarg`.
    fn next_arg(&mut self) -> Result<PyValue, PyException> {
        let idx = self.argidx;
        if idx < self.arglen {
            self.argidx = idx.saturating_add(1);
            if self.arglen < 0 {
                return Ok(match &self.single {
                    Single::Ref(v) => (*v).clone(),
                    Single::Owned(v) => v.clone(),
                    Single::Whole(f) => f(),
                });
            }
            let item = usize::try_from(idx).ok().and_then(|i| self.tuple.and_then(|t| t.get(i)));
            if let Some(v) = item {
                return Ok(v.clone());
            }
        }
        Err(type_error("not enough arguments for format string"))
    }
}

const F_LJUST: u8 = 1;
const F_SIGN: u8 = 2;
const F_BLANK: u8 = 4;
const F_ALT: u8 = 8;
const F_ZERO: u8 = 16;

struct Spec {
    flags: u8,
    width: Option<usize>,
    prec: Option<usize>,
    ch: char,
    sign: bool,
}

/// `fmt % args` for either kind of right operand.
///
/// # Errors
/// As [`percent_format`].
pub fn percent_format_args(fmt: &str, args: &FormatArgs<'_>) -> Result<String, PyException> {
    let mut ctx = match args {
        FormatArgs::Value(PyValue::Tuple(items)) => FmtCtx {
            tuple: Some(items),
            single: Single::Owned(PyValue::None),
            arglen: i64::try_from(items.len()).unwrap_or(i64::MAX),
            argidx: 0,
            dict: None,
        },
        FormatArgs::Value(v) => FmtCtx {
            tuple: None,
            single: Single::Ref(v),
            arglen: -1,
            argidx: -2,
            dict: match v {
                PyValue::Dict(d) => Some(Dict::Py(d)),
                PyValue::List(_) => Some(Dict::List),
                // CATCH-ALL: only mappings (and sequences with __getitem__) serve %(key)s.
                _ => None,
            },
        },
        FormatArgs::Mapping { lookup, whole } => FmtCtx {
            tuple: None,
            single: Single::Whole(*whole),
            arglen: -1,
            argidx: -2,
            dict: Some(Dict::Lookup(*lookup)),
        },
    };
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::with_capacity(fmt.len());
    let mut pos = 0_usize;
    while let Some(&c) = chars.get(pos) {
        pos = pos.saturating_add(1);
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.get(pos) == Some(&'%') {
            out.push('%');
            pos = pos.saturating_add(1);
            continue;
        }
        format_one(&chars, &mut pos, &mut ctx, &mut out)?;
        if ctx.dict.is_some() && ctx.argidx < ctx.arglen {
            return Err(type_error("not all arguments converted during string formatting"));
        }
    }
    if ctx.argidx < ctx.arglen && ctx.dict.is_none() {
        return Err(type_error("not all arguments converted during string formatting"));
    }
    Ok(out)
}

fn lookup_key(dict: &Dict<'_>, key: &str) -> Result<PyValue, PyException> {
    let missing = || PyException::builtin("KeyError", py_fmt::str_repr(key));
    match dict {
        Dict::Py(d) => d.get(&StrKey(key)).cloned().ok_or_else(missing),
        Dict::List => Err(type_error("list indices must be integers or slices, not str")),
        Dict::Lookup(f) => f(key).ok_or_else(missing),
    }
}

/// `*` width/precision operand: must be an `int`.
fn star_arg(v: &PyValue) -> Result<i64, PyException> {
    match v {
        PyValue::Int(i) => Ok(*i),
        PyValue::Bool(b) => Ok(i64::from(*b)),
        PyValue::BigInt(_) => Err(PyException::builtin("OverflowError", "Python int too large to convert to C ssize_t")),
        // CATCH-ALL: any non-int.
        _ => Err(type_error("* wants int")),
    }
}

/// `unicode_format_arg` after the `%`: parse, convert, pad.
fn format_one(chars: &[char], pos: &mut usize, ctx: &mut FmtCtx<'_>, out: &mut String) -> Result<(), PyException> {
    let mut exhausted = false;
    let next = |pos: &mut usize, exhausted: &mut bool| -> Option<char> {
        let c = chars.get(*pos).copied();
        match c {
            Some(_) => *pos = pos.saturating_add(1),
            None => *exhausted = true,
        }
        c
    };
    // "%(key)s"
    if chars.get(*pos) == Some(&'(') {
        let Some(dict) = &ctx.dict else {
            return Err(type_error("format requires a mapping"));
        };
        *pos = pos.saturating_add(1);
        let keystart = *pos;
        let mut pcount = 1_u32;
        while pcount > 0 {
            let Some(&c) = chars.get(*pos) else { break };
            if c == ')' {
                pcount = pcount.saturating_sub(1);
            } else if c == '(' {
                pcount = pcount.saturating_add(1);
            }
            *pos = pos.saturating_add(1);
        }
        if pcount > 0 {
            return Err(value_error("incomplete format key"));
        }
        let key: String = chars.get(keystart..pos.saturating_sub(1)).unwrap_or_default().iter().collect();
        let value = lookup_key(dict, &key)?;
        ctx.single = Single::Owned(value);
        ctx.arglen = -1;
        ctx.argidx = -2;
    }
    let mut spec = Spec { flags: 0, width: None, prec: None, ch: '\0', sign: false };
    let mut ch = chars.get(*pos).copied().unwrap_or('\0');
    // Flags.
    while let Some(c) = next(pos, &mut exhausted) {
        ch = c;
        match c {
            '-' => spec.flags |= F_LJUST,
            '+' => spec.flags |= F_SIGN,
            ' ' => spec.flags |= F_BLANK,
            '#' => spec.flags |= F_ALT,
            '0' => spec.flags |= F_ZERO,
            _ => break,
        }
    }
    // Width.
    if ch == '*' && !exhausted {
        let w = star_arg(&ctx.next_arg()?)?;
        if w < 0 {
            spec.flags |= F_LJUST;
        }
        spec.width = Some(usize::try_from(w.unsigned_abs()).unwrap_or(usize::MAX));
        if let Some(c) = next(pos, &mut exhausted) {
            ch = c;
        }
    } else if let Some(d) = ch.to_digit(10).filter(|_| !exhausted && ch.is_ascii_digit()) {
        let mut width = usize::try_from(d).unwrap_or(0);
        while let Some(c) = next(pos, &mut exhausted) {
            ch = c;
            let Some(d) = c.to_digit(10).filter(|_| c.is_ascii_digit()) else { break };
            width = width
                .checked_mul(10)
                .and_then(|w| w.checked_add(usize::try_from(d).unwrap_or(0)))
                .filter(|&w| isize::try_from(w).is_ok())
                .ok_or_else(|| value_error("width too big"))?;
        }
        spec.width = Some(width);
    }
    // Precision.
    if ch == '.' && !exhausted {
        spec.prec = Some(0);
        if let Some(c) = next(pos, &mut exhausted) {
            ch = c;
        }
        if ch == '*' && !exhausted {
            let p = star_arg(&ctx.next_arg()?)?;
            let p = i32::try_from(p).map_err(|_| {
                PyException::builtin("OverflowError", "Python int too large to convert to C int")
            })?;
            spec.prec = Some(usize::try_from(p.max(0)).unwrap_or(0));
            if let Some(c) = next(pos, &mut exhausted) {
                ch = c;
            }
        } else if let Some(d) = ch.to_digit(10).filter(|_| !exhausted && ch.is_ascii_digit()) {
            let mut prec = d;
            while let Some(c) = next(pos, &mut exhausted) {
                ch = c;
                let Some(d) = c.to_digit(10).filter(|_| c.is_ascii_digit()) else { break };
                prec = prec
                    .checked_mul(10)
                    .and_then(|p| p.checked_add(d))
                    .filter(|&p| i32::try_from(p).is_ok())
                    .ok_or_else(|| value_error("precision too big"))?;
            }
            spec.prec = Some(usize::try_from(prec).unwrap_or(0));
        }
    }
    // "h", "l", "L" length modifiers are ignored.
    if !exhausted
        && matches!(ch, 'h' | 'l' | 'L')
        && let Some(c) = next(pos, &mut exhausted)
    {
        ch = c;
    }
    if exhausted {
        return Err(value_error("incomplete format"));
    }
    spec.ch = ch;
    let v = ctx.next_arg()?;
    let text = match ch {
        's' => py_fmt::str(&v),
        'r' => py_fmt::repr(&v),
        'a' => ascii_repr(&v),
        'd' | 'i' | 'u' | 'o' | 'x' | 'X' => {
            spec.sign = true;
            format_long(&v, &spec)?
        }
        'e' | 'E' | 'f' | 'F' | 'g' | 'G' => {
            spec.sign = true;
            format_float_arg(&v, &spec)?
        }
        'c' => format_char(&v)?.to_string(),
        other => {
            let shown = if (' '..='~').contains(&other) || other == '\x1f' { other } else { '?' };
            return Err(value_error(format!(
                "unsupported format character '{shown}' (0x{:x}) at index {}",
                u32::from(other),
                pos.saturating_sub(1)
            )));
        }
    };
    output_arg(&spec, &text, out);
    Ok(())
}

/// An integer as sign + decimal digits (any size).
struct IntVal {
    neg: bool,
    digits: String,
}

impl IntVal {
    fn from_i64(i: i64) -> Self {
        Self { neg: i < 0, digits: i.unsigned_abs().to_string() }
    }

    fn from_decimal(s: &str) -> Self {
        match s.strip_prefix('-') {
            Some(d) => Self { neg: true, digits: d.to_owned() },
            None => Self { neg: false, digits: s.to_owned() },
        }
    }

    /// Digits in `base` (8 or 16), lower case.
    fn to_base(&self, base: u32) -> String {
        let mut dec: Vec<u32> = self.digits.chars().filter_map(|c| c.to_digit(10)).collect();
        let mut out: Vec<char> = Vec::new();
        while dec.iter().any(|&d| d != 0) {
            let mut rem = 0_u32;
            for d in &mut dec {
                let cur = rem.saturating_mul(10).saturating_add(*d);
                *d = cur.checked_div(base).unwrap_or(0);
                rem = cur.checked_rem(base).unwrap_or(0);
            }
            out.push(char::from_digit(rem, base).unwrap_or('0'));
        }
        if out.is_empty() {
            out.push('0');
        }
        out.iter().rev().collect()
    }
}

/// `int(v)` / `operator.index(v)` for the integer conversions.
fn int_operand(v: &PyValue, ch: char) -> Result<IntVal, PyException> {
    let wrongtype = || {
        if matches!(ch, 'o' | 'x' | 'X') {
            type_error(format!("%{ch} format: an integer is required, not {}", tp_name(v)))
        } else {
            type_error(format!("%{ch} format: a real number is required, not {}", tp_name(v)))
        }
    };
    match v {
        PyValue::Int(i) => Ok(IntVal::from_i64(*i)),
        PyValue::Bool(b) => Ok(IntVal::from_i64(i64::from(*b))),
        PyValue::BigInt(s) => Ok(IntVal::from_decimal(s)),
        PyValue::Float(f) => {
            if matches!(ch, 'o' | 'x' | 'X') {
                return Err(wrongtype());
            }
            if f.is_nan() {
                return Err(value_error("cannot convert float NaN to integer"));
            }
            if f.is_infinite() {
                return Err(PyException::builtin("OverflowError", "cannot convert float infinity to integer"));
            }
            let t = f.trunc();
            Ok(IntVal { neg: t < 0.0, digits: format!("{:.0}", t.abs()) })
        }
        // CATCH-ALL: PyNumber_Check fails for every other type.
        _ => Err(wrongtype()),
    }
}

/// `_PyUnicode_FormatLong(val, alt, prec, type)`.
fn format_long(v: &PyValue, spec: &Spec) -> Result<String, PyException> {
    let val = int_operand(v, spec.ch)?;
    let (prefix, mut digits) = match spec.ch {
        'o' => ("0o", val.to_base(8)),
        'x' | 'X' => ("0x", val.to_base(16)),
        // CATCH-ALL: 'd', 'i', 'u'.
        _ => ("", val.digits.clone()),
    };
    let neg = val.neg && digits.chars().any(|c| c != '0');
    if let Some(p) = spec.prec {
        let n = digits.chars().count();
        if p > n {
            digits = format!("{}{digits}", "0".repeat(p.saturating_sub(n)));
        }
    }
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    if spec.flags & F_ALT != 0 {
        s.push_str(prefix);
    }
    s.push_str(&digits);
    if spec.ch == 'X' {
        s = s.to_ascii_uppercase();
    }
    Ok(s)
}

/// `PyFloat_AsDouble(v)`.
fn float_operand(v: &PyValue) -> Result<f64, PyException> {
    match v {
        PyValue::Float(_) | PyValue::Int(_) | PyValue::Bool(_) | PyValue::BigInt(_) => {
            crate::py_builtins::float(v).map_err(|e| e.to_py_exception())
        }
        // CATCH-ALL: no __float__ / __index__.
        _ => Err(type_error(format!("must be real number, not {}", tp_name(v)))),
    }
}

fn format_float_arg(v: &PyValue, spec: &Spec) -> Result<String, PyException> {
    let x = float_operand(v)?;
    Ok(crate::py_fmt::double_to_string(x, spec.ch, spec.prec.unwrap_or(6), spec.flags & F_ALT != 0))
}

/// `formatchar(v)`.
fn format_char(v: &PyValue) -> Result<char, PyException> {
    let not_char = || type_error("%c requires int or char");
    let range = || PyException::builtin("OverflowError", "%c arg not in range(0x110000)");
    let cp = match v {
        PyValue::Str(s) => {
            let mut it = s.chars();
            return match (it.next(), it.next()) {
                (Some(c), None) => Ok(c),
                // CATCH-ALL: empty or longer strings.
                _ => Err(not_char()),
            };
        }
        PyValue::Int(i) => *i,
        PyValue::Bool(b) => i64::from(*b),
        PyValue::BigInt(_) => return Err(range()),
        // CATCH-ALL: not an int.
        _ => return Err(not_char()),
    };
    let cp = u32::try_from(cp).ok().filter(|&c| c <= 0x10_ffff).ok_or_else(range)?;
    // A lone surrogate cannot live in a Rust string (accepted: U+FFFD).
    Ok(char::from_u32(cp).unwrap_or('\u{fffd}'))
}

/// `unicode_format_arg_output`: sign, `#` prefix, width padding, `%.Ns` truncation.
fn output_arg(spec: &Spec, text: &str, out: &mut String) {
    let fill = if spec.sign && spec.flags & F_ZERO != 0 { '0' } else { ' ' };
    let mut body: Vec<char> = text.chars().collect();
    if matches!(spec.ch, 's' | 'r' | 'a')
        && let Some(p) = spec.prec
    {
        body.truncate(p);
    }
    let mut signchar = None;
    if spec.sign {
        match body.first() {
            Some(&c) if c == '-' || c == '+' => {
                signchar = Some(c);
                body.remove(0);
            }
            // CATCH-ALL: no sign in the converted text.
            _ => {
                if spec.flags & F_SIGN != 0 {
                    signchar = Some('+');
                } else if spec.flags & F_BLANK != 0 {
                    signchar = Some(' ');
                }
            }
        }
    }
    let alt_prefix = spec.flags & F_ALT != 0 && matches!(spec.ch, 'x' | 'X' | 'o');
    let mut prefix: Vec<char> = Vec::new();
    if alt_prefix && body.len() >= 2 {
        prefix = body.drain(..2).collect();
    }
    let len = body.len().saturating_add(prefix.len()).saturating_add(usize::from(signchar.is_some()));
    let width = spec.width.unwrap_or(0).max(len);
    let pad = width.saturating_sub(len);
    let left = spec.flags & F_LJUST == 0;
    if fill == '0' {
        if let Some(s) = signchar {
            out.push(s);
        }
        out.extend(prefix.iter());
        if left {
            out.extend(std::iter::repeat_n('0', pad));
        }
    } else {
        if left {
            out.extend(std::iter::repeat_n(' ', pad));
        }
        if let Some(s) = signchar {
            out.push(s);
        }
        out.extend(prefix.iter());
    }
    out.extend(body.iter());
    if !left {
        out.extend(std::iter::repeat_n(' ', pad));
    }
}

// ---------------------------------------------------------------------------------------
// LogRecord (logging/__init__.py:280-383)
// ---------------------------------------------------------------------------------------

/// `time.time()`.
fn now() -> f64 {
    py_datetime::time_time()
}

/// `logging._startTime`: when the logging module was imported.
fn start_time() -> f64 {
    static START: OnceLock<f64> = OnceLock::new();
    *START.get_or_init(now)
}

/// A `logging.LogRecord`. Attributes keep Python's names (snake case for the camel-case
/// ones); [`LogRecord::attr`] serves `%(name)s` lookups with the Python names.
#[derive(Debug, Clone)]
pub struct LogRecord {
    pub name: String,
    /// `record.msg` (CPACT always logs `str` messages).
    pub msg: String,
    /// `record.args`: a tuple, a non-empty dict (the single-mapping case) or `None`.
    pub args: PyValue,
    pub levelname: String,
    pub levelno: i32,
    pub pathname: String,
    pub filename: String,
    pub module: String,
    pub exc_text: Option<String>,
    pub stack_info: Option<String>,
    pub lineno: u32,
    pub created: f64,
    pub msecs: f64,
    pub relative_created: f64,
    pub process_name: String,
    pub process: u32,
    /// `record.message`, set by `Formatter.format`.
    pub message: Option<String>,
    /// `record.asctime`, set by `Formatter.format` when the format uses it.
    pub asctime: Option<String>,
    /// `extra=` attributes, in insertion order.
    pub extra: Vec<(String, PyValue)>,
}

impl LogRecord {
    /// `LogRecord(name, level, pathname, lineno, msg, args, exc_info=None)`.
    #[must_use]
    pub fn new(name: &str, level: i32, pathname: &str, lineno: u32, msg: &str, args: PyValue) -> Self {
        let ct = now();
        // A single non-empty mapping argument becomes `args` itself.
        let args = match args {
            PyValue::Tuple(mut items) if items.len() == 1 && matches!(items.first(), Some(PyValue::Dict(d)) if !d.is_empty()) => {
                items.pop().unwrap_or(PyValue::None)
            }
            other => other,
        };
        let path = Path::new(pathname);
        let filename = path.file_name().map_or_else(|| pathname.to_owned(), |f| f.to_string_lossy().into_owned());
        let module = Path::new(&filename).file_stem().map_or_else(|| filename.clone(), |s| s.to_string_lossy().into_owned());
        Self {
            name: name.to_owned(),
            msg: msg.to_owned(),
            args,
            levelname: get_level_name(level),
            levelno: level,
            pathname: pathname.to_owned(),
            filename,
            module,
            exc_text: None,
            stack_info: None,
            lineno,
            created: ct,
            // int((ct - int(ct)) * 1000) + 0.0 (gh-89047)
            msecs: ((ct - ct.trunc()) * 1000.0).trunc(),
            relative_created: (ct - start_time()) * 1000.0,
            process_name: "MainProcess".to_owned(),
            process: std::process::id(),
            message: None,
            asctime: None,
            extra: Vec::new(),
        }
    }

    /// `record.getMessage()`: `str(msg) % args` when `args` is truthy.
    ///
    /// # Errors
    /// The `%` formatting error (`TypeError`, `ValueError`, `KeyError`, ...).
    pub fn get_message(&self) -> Result<String, PyException> {
        if self.args.is_truthy() { percent_format(&self.msg, &self.args) } else { Ok(self.msg.clone()) }
    }

    /// `record.__dict__[key]` for the attributes this port has.
    #[must_use]
    pub fn attr(&self, key: &str) -> Option<PyValue> {
        let s = |v: &str| Some(PyValue::Str(v.to_owned()));
        let opt = |v: &Option<String>| Some(v.clone().map_or(PyValue::None, PyValue::Str));
        match key {
            "name" => s(&self.name),
            "msg" => s(&self.msg),
            "args" => Some(self.args.clone()),
            "levelname" => s(&self.levelname),
            "levelno" => Some(PyValue::Int(i64::from(self.levelno))),
            "pathname" => s(&self.pathname),
            "filename" => s(&self.filename),
            "module" => s(&self.module),
            "exc_info" => Some(PyValue::None),
            "exc_text" => opt(&self.exc_text),
            "stack_info" => opt(&self.stack_info),
            "lineno" => Some(PyValue::Int(i64::from(self.lineno))),
            "created" => Some(PyValue::Float(self.created)),
            "msecs" => Some(PyValue::Float(self.msecs)),
            "relativeCreated" => Some(PyValue::Float(self.relative_created)),
            "processName" => s(&self.process_name),
            "process" => Some(PyValue::Int(i64::from(self.process))),
            "message" => self.message.as_deref().and_then(s),
            "asctime" => self.asctime.as_deref().and_then(s),
            // CATCH-ALL: `extra=` attributes, else missing (KeyError).
            _ => self.extra.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()),
        }
    }

    /// `record.__dict__` (the attributes this port has, in Python's order).
    #[must_use]
    pub fn as_dict(&self) -> PyDict {
        const KEYS: [&str; 17] = [
            "name", "msg", "args", "levelname", "levelno", "pathname", "filename", "module", "exc_info", "exc_text",
            "stack_info", "lineno", "created", "msecs", "relativeCreated", "processName", "process",
        ];
        let mut d = PyDict::new();
        let extra = self.extra.iter().map(|(k, _)| k.as_str());
        for key in KEYS.into_iter().chain(extra).chain(["message", "asctime"]) {
            if let Some(v) = self.attr(key) {
                d.insert(PyKey::str(key), v);
            }
        }
        d
    }
}

// ---------------------------------------------------------------------------------------
// Time: Formatter.converter (time.localtime by default); see `crate::py_datetime`
// ---------------------------------------------------------------------------------------

/// `Formatter.converter`: seconds since the epoch → broken-down time (`time.localtime`
/// or `time.gmtime`; both can raise).
pub type Converter = fn(f64) -> Result<StructTime, PyException>;

static CONVERTER: RwLock<Converter> = RwLock::new(py_datetime::localtime);

/// `logging.Formatter.converter = conv` (Python's default is `time.localtime`).
pub fn set_converter(conv: Converter) {
    *write(&CONVERTER) = conv;
}

/// The current `Formatter.converter`.
#[must_use]
pub fn converter() -> Converter {
    *read(&CONVERTER)
}

// ---------------------------------------------------------------------------------------
// Filters (logging/__init__.py:753-840)
// ---------------------------------------------------------------------------------------

/// A `logging.Filter` (or any object with a `filter(record)` method). It may rewrite the
/// record; returning `false` drops it.
pub trait Filter: Any + Send + Sync {
    fn filter(&self, record: &mut LogRecord) -> bool;
}

/// `logging.Filter(name)`: passes records of `name` and its children.
#[derive(Debug, Clone, Default)]
pub struct NameFilter {
    name: String,
}

impl NameFilter {
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self { name: name.to_owned() }
    }
}

impl Filter for NameFilter {
    fn filter(&self, record: &mut LogRecord) -> bool {
        if self.name.is_empty() || self.name == record.name {
            return true;
        }
        if !record.name.starts_with(&self.name) {
            return false;
        }
        record.name.get(self.name.len()..).is_some_and(|rest| rest.starts_with('.'))
    }
}

/// `Filterer.filter(record)`: every filter in order until one rejects the record.
fn run_filters(filters: &[Arc<dyn Filter>], record: &mut LogRecord) -> bool {
    filters.iter().all(|f| f.filter(record))
}

fn add_filter_to(list: &Mutex<Vec<Arc<dyn Filter>>>, filter: Arc<dyn Filter>) {
    let mut l = lock(list);
    if !l.iter().any(|f| std::ptr::addr_eq(Arc::as_ptr(f), Arc::as_ptr(&filter))) {
        l.push(filter);
    }
}

fn remove_filter_from(list: &Mutex<Vec<Arc<dyn Filter>>>, filter: &Arc<dyn Filter>) {
    let mut l = lock(list);
    if let Some(i) = l.iter().position(|f| std::ptr::addr_eq(Arc::as_ptr(f), Arc::as_ptr(filter))) {
        l.remove(i);
    }
}

// ---------------------------------------------------------------------------------------
// Formatters (logging/__init__.py:421-708)
// ---------------------------------------------------------------------------------------

/// `logging.Formatter` behaviour; implementors override pieces as Python subclasses do
/// (`colorlog.ColoredFormatter` overrides `format_message`).
pub trait Format: Send + Sync {
    /// The `logging.Formatter` state (format string, `datefmt`).
    fn base(&self) -> &Formatter;

    /// `Formatter.format(record)`.
    ///
    /// # Errors
    /// Formatting errors (`getMessage`, missing fields, `strftime`).
    fn format(&self, record: &mut LogRecord) -> Result<String, PyException> {
        formatter_format(self, record)
    }

    /// `Formatter.formatMessage(record)`.
    ///
    /// # Errors
    /// `ValueError: Formatting field not found in record: 'x'` and `%` errors.
    fn format_message(&self, record: &LogRecord) -> Result<String, PyException> {
        self.base().style_format(record, None)
    }

    /// `Formatter.formatTime(record, datefmt)`.
    ///
    /// # Errors
    /// `strftime` errors.
    fn format_time(&self, record: &LogRecord, datefmt: Option<&str>) -> Result<String, PyException> {
        self.base().default_format_time(record, datefmt)
    }

    /// `Formatter.usesTime()`.
    fn uses_time(&self) -> bool {
        self.base().uses_time()
    }
}

/// `Formatter.format` (logging/__init__.py:674): message, asctime, formatMessage, then
/// the cached exception text and stack info.
///
/// # Errors
/// As [`Format::format`].
pub fn formatter_format<F: Format + ?Sized>(f: &F, record: &mut LogRecord) -> Result<String, PyException> {
    record.message = Some(record.get_message()?);
    if f.uses_time() {
        record.asctime = Some(f.format_time(record, f.base().datefmt())?);
    }
    let mut s = f.format_message(record)?;
    for extra in [&record.exc_text, &record.stack_info].into_iter().flatten() {
        if !extra.is_empty() {
            if !s.ends_with('\n') {
                s.push('\n');
            }
            s.push_str(extra);
        }
    }
    Ok(s)
}

/// Extra `%(name)s` attributes consulted before the record's own (`ColoredRecord`).
pub type AttrLookup<'a> = &'a dyn Fn(&str) -> Option<PyValue>;

/// `logging.Formatter(fmt, datefmt)` with `style='%'`.
#[derive(Debug, Clone)]
pub struct Formatter {
    fmt: String,
    datefmt: Option<String>,
}

/// `PercentStyle.default_format`.
const DEFAULT_FORMAT: &str = "%(message)s";
/// `Formatter.default_time_format`.
const DEFAULT_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";
/// `Formatter.default_msec_format`.
const DEFAULT_MSEC_FORMAT: &str = "%s,%03d";

impl Formatter {
    /// `logging.Formatter(fmt=None, datefmt=None, style='%', validate=True)`.
    ///
    /// # Errors
    /// `ValueError: Invalid format '...' for '%' style` (validation).
    pub fn new(fmt: Option<&str>, datefmt: Option<&str>) -> Result<Self, PyException> {
        let fmt = fmt.filter(|f| !f.is_empty()).unwrap_or(DEFAULT_FORMAT).to_owned();
        if !validate_percent(&fmt) {
            return Err(value_error(format!("Invalid format '{fmt}' for '%' style")));
        }
        Ok(Self { fmt, datefmt: datefmt.map(str::to_owned) })
    }

    /// `formatter._fmt`.
    #[must_use]
    pub fn fmt(&self) -> &str {
        &self.fmt
    }

    /// `formatter.datefmt`.
    #[must_use]
    pub fn datefmt(&self) -> Option<&str> {
        self.datefmt.as_deref()
    }

    /// `PercentStyle.usesTime()`.
    #[must_use]
    pub fn uses_time(&self) -> bool {
        self.fmt.contains("%(asctime)")
    }

    /// `PercentStyle.format(record)`: `fmt % record.__dict__`, with `extra` attributes
    /// looked up first (colorlog's `ColoredRecord` adds its escape codes this way).
    ///
    /// # Errors
    /// `ValueError: Formatting field not found in record: 'x'` (from the `KeyError`) and
    /// other `%` errors.
    pub fn style_format(&self, record: &LogRecord, extra: Option<AttrLookup<'_>>) -> Result<String, PyException> {
        let lookup = |k: &str| extra.and_then(|e| e(k)).or_else(|| record.attr(k));
        let whole = || PyValue::Dict(record.as_dict());
        match percent_format_args(&self.fmt, &FormatArgs::Mapping { lookup: &lookup, whole: &whole }) {
            Err(e) if e.type_name() == "KeyError" => {
                Err(value_error(format!("Formatting field not found in record: {}", e.message)).with_context(e))
            }
            other => other,
        }
    }

    /// `Formatter.formatTime` (logging/__init__.py:606).
    ///
    /// # Errors
    /// `strftime` errors.
    pub fn default_format_time(&self, record: &LogRecord, datefmt: Option<&str>) -> Result<String, PyException> {
        let ct = converter()(record.created)?;
        match datefmt.filter(|d| !d.is_empty()) {
            Some(d) => strftime(d, &ct),
            None => {
                let s = strftime(DEFAULT_TIME_FORMAT, &ct)?;
                percent_format(DEFAULT_MSEC_FORMAT, &PyValue::Tuple(vec![PyValue::Str(s), PyValue::Float(record.msecs)]))
            }
        }
    }
}

impl Format for Formatter {
    fn base(&self) -> &Formatter {
        self
    }
}

/// `PercentStyle.validation_pattern.search(fmt)`:
/// `%\(\w+\)[#0+ -]*(\*|\d+)?(\.(\*|\d+))?[diouxefgcrsa%]` (re.I).
fn validate_percent(fmt: &str) -> bool {
    let chars: Vec<char> = fmt.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let word = |c: char| c == '_' || crate::py_str::is_alnum(c);
    let digits_from = |mut i: usize| {
        let start = i;
        while at(i).is_some_and(crate::py_str::is_decimal) {
            i = i.saturating_add(1);
        }
        (i > start).then_some(i)
    };
    (0..chars.len()).any(|start| {
        if at(start) != Some('%') || at(start.saturating_add(1)) != Some('(') {
            return false;
        }
        let mut i = start.saturating_add(2);
        let name_start = i;
        while at(i).is_some_and(word) {
            i = i.saturating_add(1);
        }
        if i == name_start || at(i) != Some(')') {
            return false;
        }
        i = i.saturating_add(1);
        while at(i).is_some_and(|c| "#0+ -".contains(c)) {
            i = i.saturating_add(1);
        }
        if at(i) == Some('*') {
            i = i.saturating_add(1);
        } else if let Some(j) = digits_from(i) {
            i = j;
        }
        if at(i) == Some('.') {
            let after = i.saturating_add(1);
            if at(after) == Some('*') {
                i = after.saturating_add(1);
            } else if let Some(j) = digits_from(after) {
                i = j;
            }
        }
        at(i).is_some_and(|c| "diouxefgcrsa%".contains(c.to_ascii_lowercase()))
    })
}

/// `logging._defaultFormatter`.
fn default_formatter() -> &'static Formatter {
    static DEFAULT: OnceLock<Formatter> = OnceLock::new();
    DEFAULT.get_or_init(|| Formatter { fmt: DEFAULT_FORMAT.to_owned(), datefmt: None })
}

// ---------------------------------------------------------------------------------------
// Handlers (logging/__init__.py:845-1258)
// ---------------------------------------------------------------------------------------

/// `threading.RLock`: the per-handler I/O lock (re-entrant: `emit` calls `flush`).
#[derive(Debug, Default)]
pub struct RLock {
    state: Mutex<Option<(ThreadId, usize)>>,
    cv: Condvar,
}

/// Releases one level of an [`RLock`] on drop.
#[derive(Debug)]
pub struct RLockGuard<'a>(&'a RLock);

impl RLock {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `lock.acquire()`.
    pub fn acquire(&self) -> RLockGuard<'_> {
        let me = std::thread::current().id();
        let mut st = lock(&self.state);
        loop {
            match &mut *st {
                None => {
                    *st = Some((me, 1));
                    break;
                }
                Some((owner, count)) if *owner == me => {
                    *count = count.saturating_add(1);
                    break;
                }
                Some(_) => st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner),
            }
        }
        RLockGuard(self)
    }
}

impl Drop for RLockGuard<'_> {
    fn drop(&mut self) {
        let mut st = lock(&self.0.state);
        if let Some((_, count)) = &mut *st {
            *count = count.saturating_sub(1);
            if *count == 0 {
                *st = None;
                self.0.cv.notify_one();
            }
        }
    }
}

/// The state every `logging.Handler` has: level, formatter, filters, lock, `_closed`.
pub struct HandlerCore {
    level: AtomicI32,
    formatter: RwLock<Option<Arc<dyn Format>>>,
    filters: Mutex<Vec<Arc<dyn Filter>>>,
    lock: RLock,
    closed: AtomicBool,
    name: Mutex<Option<String>>,
}

impl std::fmt::Debug for HandlerCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandlerCore")
            .field("level", &self.level())
            .field("closed", &self.closed())
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

impl HandlerCore {
    /// `Handler.__init__(level)` minus the `_handlerList` registration ([`add_handler_ref`]).
    #[must_use]
    pub fn new(level: i32) -> Self {
        Self {
            level: AtomicI32::new(level),
            formatter: RwLock::new(None),
            filters: Mutex::new(Vec::new()),
            lock: RLock::new(),
            closed: AtomicBool::new(false),
            name: Mutex::new(None),
        }
    }

    /// `handler.level`.
    #[must_use]
    pub fn level(&self) -> i32 {
        self.level.load(Ordering::SeqCst)
    }

    /// `handler.setLevel(level)`.
    pub fn set_level(&self, level: impl Into<i32>) {
        self.level.store(level.into(), Ordering::SeqCst);
    }

    /// `handler.formatter`.
    #[must_use]
    pub fn formatter(&self) -> Option<Arc<dyn Format>> {
        read(&self.formatter).clone()
    }

    /// `handler.setFormatter(fmt)`.
    pub fn set_formatter(&self, fmt: Option<Arc<dyn Format>>) {
        *write(&self.formatter) = fmt;
    }

    /// `handler.addFilter(filter)` (no duplicates).
    pub fn add_filter(&self, filter: Arc<dyn Filter>) {
        add_filter_to(&self.filters, filter);
    }

    /// `handler.removeFilter(filter)`.
    pub fn remove_filter(&self, filter: &Arc<dyn Filter>) {
        remove_filter_from(&self.filters, filter);
    }

    /// `handler.filters`.
    #[must_use]
    pub fn filters(&self) -> Vec<Arc<dyn Filter>> {
        lock(&self.filters).clone()
    }

    /// `Filterer.filter(record)`.
    pub fn filter(&self, record: &mut LogRecord) -> bool {
        let filters = self.filters();
        run_filters(&filters, record)
    }

    /// `handler.acquire()` (released when the guard drops).
    pub fn acquire(&self) -> RLockGuard<'_> {
        self.lock.acquire()
    }

    /// `handler._closed`.
    #[must_use]
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// `Handler.close()`: `_closed = True`.
    pub fn close_base(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// `handler.name`.
    #[must_use]
    pub fn name(&self) -> Option<String> {
        lock(&self.name).clone()
    }

    /// `handler.name = name`.
    pub fn set_name(&self, name: Option<&str>) {
        *lock(&self.name) = name.map(str::to_owned);
    }
}

/// A `logging.Handler`. `emit` runs with the handler lock held ([`Handler::handle`]).
/// Errors are Python exceptions that escape the call (Python's `emit` catches most and
/// calls `handleError`; see [`stream_emit`]).
pub trait Handler: Any + Send + Sync {
    fn core(&self) -> &HandlerCore;

    /// `handler.emit(record)`.
    ///
    /// # Errors
    /// An exception the handler does not route to `handleError`.
    fn emit(&self, record: &mut LogRecord) -> Result<(), PyException>;

    /// `handler.flush()`.
    ///
    /// # Errors
    /// The stream's flush error.
    fn flush(&self) -> Result<(), PyException> {
        Ok(())
    }

    /// `handler.close()`.
    ///
    /// # Errors
    /// The stream's close error.
    fn close(&self) -> Result<(), PyException> {
        self.core().close_base();
        Ok(())
    }

    /// `repr(handler)`.
    fn repr(&self) -> String {
        format!("<Handler ({})>", get_level_name(self.core().level()))
    }

    /// `handler.handle(record)`: filters, then `emit` under the lock.
    ///
    /// # Errors
    /// What `emit` raises.
    fn handle(&self, record: &mut LogRecord) -> Result<bool, PyException> {
        let rv = self.core().filter(record);
        if rv {
            let _guard = self.core().acquire();
            self.emit(record)?;
        }
        Ok(rv)
    }

    /// `handler.format(record)` with the handler's formatter or the default one.
    ///
    /// # Errors
    /// Formatting errors.
    fn format(&self, record: &mut LogRecord) -> Result<String, PyException> {
        match self.core().formatter() {
            Some(f) => f.format(record),
            None => default_formatter().format(record),
        }
    }

    /// `handler.handleError(record)` for the exception being handled.
    ///
    /// # Errors
    /// A non-`OSError` raised while writing the report to `sys.stderr`.
    fn handle_error(&self, record: &LogRecord, exc: &PyException) -> Result<(), PyException> {
        handle_error(record, exc)
    }
}

fn handler_list() -> &'static Mutex<Vec<Weak<dyn Handler>>> {
    static LIST: OnceLock<Mutex<Vec<Weak<dyn Handler>>>> = OnceLock::new();
    LIST.get_or_init(|| Mutex::new(Vec::new()))
}

/// `logging._addHandlerRef(handler)`: every handler constructor registers itself so
/// `logging.shutdown()` flushes and closes it (weakly held, as in Python).
pub fn add_handler_ref(handler: &Arc<dyn Handler>) {
    lock(handler_list()).push(Arc::downgrade(handler));
}

/// `OSError` and its subclasses (by the name Python prints).
fn is_os_error(type_name: &str) -> bool {
    crate::py_exception::is_os_error_class(type_name)
}

/// `ValueError` and its subclasses (by the name Python prints).
fn is_value_error(type_name: &str) -> bool {
    matches!(type_name, "ValueError" | "UnicodeError" | "UnicodeEncodeError" | "UnicodeDecodeError")
}

/// `Handler.handleError(record)` (logging/__init__.py:1016): the report goes to the
/// current `sys.stderr`; an `OSError` while writing it is ignored.
///
/// # Errors
/// Any other exception raised while writing the report.
pub fn handle_error(record: &LogRecord, exc: &PyException) -> Result<(), PyException> {
    if !raise_exceptions() {
        return Ok(());
    }
    let err = py_sys::stderr();
    let report = || -> Result<(), StreamError> {
        err.write("--- Logging error ---\n")?;
        py_sys::print_exception(exc, err.as_ref())?;
        // The calling frames cannot be reproduced (D11); the header is kept.
        err.write("Call stack:\n")?;
        err.write(&format!("Message: {}\nArguments: {}\n", py_fmt::str_repr(&record.msg), py_fmt::str(&record.args)))?;
        Ok(())
    };
    match report() {
        Ok(()) => Ok(()),
        Err(e) if is_os_error(e.type_name()) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// `StreamHandler.emit` (logging/__init__.py:1098): format, one `write(msg + "\n")`,
/// flush; any exception goes to `handleError`.
///
/// # Errors
/// What `handleError` raises.
pub fn stream_emit<H: Handler + ?Sized>(
    handler: &H,
    stream: Option<Arc<dyn TextStream>>,
    record: &mut LogRecord,
) -> Result<(), PyException> {
    let attempt = || -> Result<(), PyException> {
        let msg = handler.format(record)?;
        let stream = stream
            .ok_or_else(|| PyException::builtin("AttributeError", "'NoneType' object has no attribute 'write'"))?;
        stream.write(&format!("{msg}\n")).map_err(PyException::from)?;
        handler.flush()
    };
    match attempt() {
        Ok(()) => Ok(()),
        Err(e) => handler.handle_error(record, &e),
    }
}

enum StreamSlot {
    Fixed(RwLock<Option<Arc<dyn TextStream>>>),
    /// `_StderrHandler.stream` is whatever `sys.stderr` is now.
    SysStderr,
}

/// `logging.StreamHandler(stream=None)` (writes to `sys.stderr` as it is at construction).
pub struct StreamHandler {
    core: HandlerCore,
    stream: StreamSlot,
    class_name: &'static str,
}

impl std::fmt::Debug for StreamHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.repr())
    }
}

impl StreamHandler {
    /// `logging.StreamHandler(stream)`; `None` = the current `sys.stderr`.
    #[must_use]
    pub fn new(stream: Option<Arc<dyn TextStream>>) -> Arc<Self> {
        let stream = stream.unwrap_or_else(py_sys::stderr);
        let h = Arc::new(Self {
            core: HandlerCore::new(NOTSET),
            stream: StreamSlot::Fixed(RwLock::new(Some(stream))),
            class_name: "StreamHandler",
        });
        add_handler_ref(&(Arc::clone(&h) as Arc<dyn Handler>));
        h
    }

    /// `handler.stream`.
    #[must_use]
    pub fn stream(&self) -> Option<Arc<dyn TextStream>> {
        match &self.stream {
            StreamSlot::Fixed(s) => read(s).clone(),
            StreamSlot::SysStderr => Some(py_sys::stderr()),
        }
    }

    /// `handler.setStream(stream)`: the old stream, or `None` when unchanged.
    ///
    /// # Errors
    /// The flush error of the old stream.
    pub fn set_stream(&self, stream: Arc<dyn TextStream>) -> Result<Option<Arc<dyn TextStream>>, PyException> {
        let StreamSlot::Fixed(slot) = &self.stream else {
            return Ok(None);
        };
        let old = read(slot).clone();
        if old.as_ref().is_some_and(|o| py_sys::same_stream(o, &stream)) {
            return Ok(None);
        }
        let _guard = self.core.acquire();
        self.flush()?;
        *write(slot) = Some(stream);
        Ok(old)
    }
}

/// `StreamHandler.flush()`.
fn flush_stream(core: &HandlerCore, stream: Option<Arc<dyn TextStream>>) -> Result<(), PyException> {
    let _guard = core.acquire();
    if let Some(s) = stream {
        s.flush()?;
    }
    Ok(())
}

/// `StreamHandler.__repr__`.
fn stream_repr(class_name: &str, stream: Option<&Arc<dyn TextStream>>, level: i32) -> String {
    let name = stream.map(|s| s.name()).unwrap_or_default();
    let name = if name.is_empty() { name } else { format!("{name} ") };
    format!("<{class_name} {name}({})>", get_level_name(level))
}

impl Handler for StreamHandler {
    fn core(&self) -> &HandlerCore {
        &self.core
    }

    fn emit(&self, record: &mut LogRecord) -> Result<(), PyException> {
        stream_emit(self, self.stream(), record)
    }

    fn flush(&self) -> Result<(), PyException> {
        flush_stream(&self.core, self.stream())
    }

    fn repr(&self) -> String {
        stream_repr(self.class_name, self.stream().as_ref(), self.core.level())
    }
}

/// `logging.FileHandler(filename, mode='a', encoding=None, delay=False)`.
pub struct FileHandler {
    core: HandlerCore,
    base_filename: PathBuf,
    mode: WriteMode,
    encoding: Option<Encoding>,
    stream: RwLock<Option<Arc<dyn TextStream>>>,
}

impl std::fmt::Debug for FileHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.repr())
    }
}

impl FileHandler {
    /// `logging.FileHandler(filename, mode, encoding, delay)`; `encoding=None` is the
    /// locale encoding.
    ///
    /// # Errors
    /// The `OSError` of `open()` (the handler is not created).
    pub fn new(filename: &Path, mode: WriteMode, encoding: Option<Encoding>, delay: bool) -> Result<Arc<Self>, PyException> {
        let base_filename = PathBuf::from(crate::py_os_path::abspath(&filename.to_string_lossy())?);
        let stream = if delay {
            None
        } else {
            Some(Arc::new(TextIoWrapper::open(&base_filename, mode, encoding)?) as Arc<dyn TextStream>)
        };
        let h = Arc::new(Self { core: HandlerCore::new(NOTSET), base_filename, mode, encoding, stream: RwLock::new(stream) });
        add_handler_ref(&(Arc::clone(&h) as Arc<dyn Handler>));
        Ok(h)
    }

    /// `handler.baseFilename`.
    #[must_use]
    pub fn base_filename(&self) -> &Path {
        &self.base_filename
    }

    /// `handler.stream`.
    #[must_use]
    pub fn stream(&self) -> Option<Arc<dyn TextStream>> {
        read(&self.stream).clone()
    }

    fn open(&self) -> Result<Arc<dyn TextStream>, PyException> {
        Ok(Arc::new(TextIoWrapper::open(&self.base_filename, self.mode, self.encoding)?))
    }
}

impl Handler for FileHandler {
    fn core(&self) -> &HandlerCore {
        &self.core
    }

    fn emit(&self, record: &mut LogRecord) -> Result<(), PyException> {
        if self.stream().is_none() && (self.mode != WriteMode::Write || !self.core.closed()) {
            // Python reopens outside the try block: an open error escapes the logging call.
            let s = self.open()?;
            *write(&self.stream) = Some(s);
        }
        match self.stream() {
            Some(s) => stream_emit(self, Some(s), record),
            None => Ok(()),
        }
    }

    fn flush(&self) -> Result<(), PyException> {
        flush_stream(&self.core, self.stream())
    }

    fn close(&self) -> Result<(), PyException> {
        let _guard = self.core.acquire();
        let mut result = Ok(());
        if self.stream().is_some() {
            let flushed = self.flush();
            let stream = write(&self.stream).take();
            let closed = stream.map_or(Ok(()), |s| s.close().map_err(PyException::from));
            result = match (flushed, closed) {
                (Err(f), Err(c)) => Err(c.with_context(f)),
                (Err(f), Ok(())) => Err(f),
                (Ok(()), c) => c,
            };
        }
        self.core.close_base();
        result
    }

    fn repr(&self) -> String {
        format!("<FileHandler {} ({})>", self.base_filename.display(), get_level_name(self.core.level()))
    }
}

// ---------------------------------------------------------------------------------------
// Loggers and the manager (logging/__init__.py:1261-1800)
// ---------------------------------------------------------------------------------------

struct LoggerInner {
    name: String,
    level: AtomicI32,
    parent: RwLock<Option<Arc<LoggerInner>>>,
    propagate: AtomicBool,
    handlers: Mutex<Vec<Arc<dyn Handler>>>,
    filters: Mutex<Vec<Arc<dyn Filter>>>,
    disabled: AtomicBool,
    is_root: bool,
}

impl LoggerInner {
    fn new(name: &str, level: i32, is_root: bool) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            level: AtomicI32::new(level),
            parent: RwLock::new(None),
            propagate: AtomicBool::new(true),
            handlers: Mutex::new(Vec::new()),
            filters: Mutex::new(Vec::new()),
            disabled: AtomicBool::new(false),
            is_root,
        })
    }

    fn parent(&self) -> Option<Arc<Self>> {
        read(&self.parent).clone()
    }
}

/// `loggerDict` entry: a logger or a `PlaceHolder` listing the loggers below it.
enum Node {
    Logger(Arc<LoggerInner>),
    PlaceHolder(Vec<Arc<LoggerInner>>),
}

struct Manager {
    root: Arc<LoggerInner>,
    logger_dict: HashMap<String, Node>,
}

static MANAGER_DISABLE: AtomicI32 = AtomicI32::new(0);
static EMITTED_NO_HANDLER_WARNING: AtomicBool = AtomicBool::new(false);

fn last_resort_slot() -> &'static RwLock<Option<Arc<dyn Handler>>> {
    static SLOT: OnceLock<RwLock<Option<Arc<dyn Handler>>>> = OnceLock::new();
    SLOT.get_or_init(|| {
        // _defaultLastResort = _StderrHandler(WARNING)
        let h: Arc<dyn Handler> = Arc::new(StreamHandler {
            core: HandlerCore::new(WARNING),
            stream: StreamSlot::SysStderr,
            class_name: "_StderrHandler",
        });
        add_handler_ref(&h);
        RwLock::new(Some(h))
    })
}

fn manager() -> &'static Mutex<Manager> {
    static MANAGER: OnceLock<Mutex<Manager>> = OnceLock::new();
    MANAGER.get_or_init(|| {
        // Module import order: _startTime, lastResort, root, Manager, atexit.register(shutdown).
        let _ = start_time();
        let _ = last_resort_slot();
        let root = LoggerInner::new("root", WARNING, true);
        let shutdown_fn: fn() -> Result<(), PyException> = shutdown;
        let repr = format!("<function shutdown at {}>", py_sys::format_address((shutdown_fn as *const ()).addr()));
        py_sys::atexit_register(repr, Box::new(shutdown));
        Mutex::new(Manager { root, logger_dict: HashMap::new() })
    })
}

/// `import logging`: creates the root logger and `lastResort` and registers
/// `logging.shutdown` with `atexit`. Called implicitly by every entry point; call it
/// explicitly where Python imports `logging` before other `atexit` users (colorama).
pub fn import() {
    let _ = manager();
}

/// `logging.lastResort`.
#[must_use]
pub fn last_resort() -> Option<Arc<dyn Handler>> {
    read(last_resort_slot()).clone()
}

/// `logging.lastResort = handler`.
pub fn set_last_resort(handler: Option<Arc<dyn Handler>>) {
    *write(last_resort_slot()) = handler;
}

/// `logging.disable(level)`.
pub fn disable(level: impl Into<i32>) {
    import();
    MANAGER_DISABLE.store(level.into(), Ordering::SeqCst);
}

/// `logging.shutdown()`: flush and close every live handler, newest first. `OSError` and
/// `ValueError` are ignored.
///
/// # Errors
/// Any other exception (while `logging.raiseExceptions` is true).
pub fn shutdown() -> Result<(), PyException> {
    let list: Vec<Weak<dyn Handler>> = lock(handler_list()).clone();
    for wr in list.iter().rev() {
        let Some(h) = wr.upgrade() else { continue };
        let _guard = h.core().acquire();
        if let Err(e) = h.flush().and_then(|()| h.close())
            && !is_os_error(e.type_name())
            && !is_value_error(e.type_name())
            && raise_exceptions()
        {
            return Err(e);
        }
    }
    Ok(())
}

/// `Manager._fixupParents(alogger)`.
fn fixup_parents(m: &mut Manager, alogger: &Arc<LoggerInner>) {
    let name = alogger.name.as_str();
    let mut i = name.rfind('.');
    let mut rv: Option<Arc<LoggerInner>> = None;
    while let Some(dot) = i.filter(|&d| d > 0) {
        if rv.is_some() {
            break;
        }
        let substr = name.get(..dot).unwrap_or_default();
        match m.logger_dict.get_mut(substr) {
            None => {
                m.logger_dict.insert(substr.to_owned(), Node::PlaceHolder(vec![Arc::clone(alogger)]));
            }
            Some(Node::Logger(l)) => rv = Some(Arc::clone(l)),
            Some(Node::PlaceHolder(children)) => {
                if !children.iter().any(|c| Arc::ptr_eq(c, alogger)) {
                    children.push(Arc::clone(alogger));
                }
            }
        }
        // name.rfind(".", 0, i - 1): the code point before the dot is not searched.
        let before = substr.char_indices().next_back().map_or(0, |(b, _)| b);
        i = substr.get(..before).and_then(|s| s.rfind('.'));
    }
    *write(&alogger.parent) = Some(rv.unwrap_or_else(|| Arc::clone(&m.root)));
}

/// `Manager._fixupChildren(ph, alogger)`.
fn fixup_children(children: &[Arc<LoggerInner>], alogger: &Arc<LoggerInner>) {
    let namelen = crate::py_str::len(&alogger.name);
    for c in children {
        let Some(cparent) = c.parent() else { continue };
        if crate::py_str::prefix(&cparent.name, namelen) != alogger.name {
            *write(&alogger.parent) = Some(cparent);
            *write(&c.parent) = Some(Arc::clone(alogger));
        }
    }
}

/// `logging.getLogger(name)`: a cheap handle; loggers with the same name share state.
#[must_use]
pub fn get_logger(name: &str) -> Logger {
    let mut m = lock(manager());
    if name.is_empty() || name == m.root.name {
        return Logger { inner: Arc::clone(&m.root) };
    }
    let inner = match m.logger_dict.remove(name) {
        Some(Node::Logger(l)) => {
            m.logger_dict.insert(name.to_owned(), Node::Logger(Arc::clone(&l)));
            l
        }
        Some(Node::PlaceHolder(children)) => {
            let rv = LoggerInner::new(name, NOTSET, false);
            m.logger_dict.insert(name.to_owned(), Node::Logger(Arc::clone(&rv)));
            fixup_children(&children, &rv);
            fixup_parents(&mut m, &rv);
            rv
        }
        None => {
            let rv = LoggerInner::new(name, NOTSET, false);
            m.logger_dict.insert(name.to_owned(), Node::Logger(Arc::clone(&rv)));
            fixup_parents(&mut m, &rv);
            rv
        }
    };
    Logger { inner }
}

/// `logging.getLogger(name)`: a cheap handle; loggers with the same name share state.
#[derive(Clone)]
pub struct Logger {
    inner: Arc<LoggerInner>,
}

impl PartialEq for Logger {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for Logger {}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger").field("name", &self.inner.name).finish_non_exhaustive()
    }
}

impl Logger {
    /// `logger.name`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    #[track_caller]
    pub fn debug(&self, msg: impl AsRef<str>) {
        self.log(Level::Debug, msg.as_ref());
    }

    #[track_caller]
    pub fn info(&self, msg: impl AsRef<str>) {
        self.log(Level::Info, msg.as_ref());
    }

    #[track_caller]
    pub fn warning(&self, msg: impl AsRef<str>) {
        self.log(Level::Warning, msg.as_ref());
    }

    #[track_caller]
    pub fn error(&self, msg: impl AsRef<str>) {
        self.log(Level::Error, msg.as_ref());
    }

    #[track_caller]
    pub fn critical(&self, msg: impl AsRef<str>) {
        self.log(Level::Critical, msg.as_ref());
    }

    /// `logger.log(level, msg)` with no arguments (the message is not %-formatted).
    #[track_caller]
    pub fn log(&self, level: Level, msg: &str) {
        // An exception escaping a logging call is dropped here (see the module notes).
        let _ = self.try_log(level.value(), msg, PyValue::Tuple(Vec::new()));
    }

    /// `logger.log(level, fmt, *args)`: `fmt % args` is applied when the record is
    /// formatted, as Python does.
    #[track_caller]
    pub fn log_args(&self, level: Level, fmt: &str, args: &[PyValue]) {
        let _ = self.try_log(level.value(), fmt, PyValue::Tuple(args.to_vec()));
    }

    /// `logger.log(level, msg, *args)` for any numeric level; `args` is the argument
    /// tuple (or `PyValue::Tuple(vec![])` for none).
    ///
    /// # Errors
    /// An exception Python would let escape the logging call.
    #[track_caller]
    pub fn try_log(&self, level: i32, msg: &str, args: PyValue) -> Result<(), PyException> {
        if self.is_enabled_for(level) {
            let loc = std::panic::Location::caller();
            let mut record = LogRecord::new(&self.inner.name, level, loc.file(), loc.line(), msg, args);
            self.handle(&mut record)?;
        }
        Ok(())
    }

    /// `logger.handle(record)`: logger filters, then every relevant handler.
    ///
    /// # Errors
    /// What a handler raises.
    pub fn handle(&self, record: &mut LogRecord) -> Result<(), PyException> {
        if !self.inner.disabled.load(Ordering::SeqCst) {
            let filters = lock(&self.inner.filters).clone();
            if run_filters(&filters, record) {
                self.call_handlers(record)?;
            }
        }
        Ok(())
    }

    /// `logger.callHandlers(record)` (logging/__init__.py:1690).
    ///
    /// # Errors
    /// What a handler raises, or a failed write of the no-handler warning.
    pub fn call_handlers(&self, record: &mut LogRecord) -> Result<(), PyException> {
        let mut c = Some(Arc::clone(&self.inner));
        let mut found = 0_usize;
        while let Some(cur) = c {
            let handlers = lock(&cur.handlers).clone();
            for h in handlers {
                found = found.saturating_add(1);
                if record.levelno >= h.core().level() {
                    h.handle(record)?;
                }
            }
            c = if cur.propagate.load(Ordering::SeqCst) { cur.parent() } else { None };
        }
        if found == 0 {
            if let Some(lr) = last_resort() {
                if record.levelno >= lr.core().level() {
                    lr.handle(record)?;
                }
            } else if raise_exceptions() && !EMITTED_NO_HANDLER_WARNING.load(Ordering::SeqCst) {
                py_sys::stderr().write(&format!("No handlers could be found for logger \"{}\"\n", self.inner.name))?;
                EMITTED_NO_HANDLER_WARNING.store(true, Ordering::SeqCst);
            }
        }
        Ok(())
    }

    /// `logger.level`.
    #[must_use]
    pub fn level(&self) -> i32 {
        self.inner.level.load(Ordering::SeqCst)
    }

    /// `logger.setLevel(level)`.
    pub fn set_level(&self, level: impl Into<i32>) {
        self.inner.level.store(level.into(), Ordering::SeqCst);
    }

    /// `logger.getEffectiveLevel()`.
    #[must_use]
    pub fn get_effective_level(&self) -> i32 {
        let mut cur = Some(Arc::clone(&self.inner));
        while let Some(l) = cur {
            let level = l.level.load(Ordering::SeqCst);
            if level != 0 {
                return level;
            }
            cur = l.parent();
        }
        NOTSET
    }

    /// `logger.isEnabledFor(level)`.
    #[must_use]
    pub fn is_enabled_for(&self, level: i32) -> bool {
        if self.inner.disabled.load(Ordering::SeqCst) {
            return false;
        }
        if MANAGER_DISABLE.load(Ordering::SeqCst) >= level {
            return false;
        }
        level >= self.get_effective_level()
    }

    /// `logger.propagate`.
    #[must_use]
    pub fn propagate(&self) -> bool {
        self.inner.propagate.load(Ordering::SeqCst)
    }

    /// `logger.propagate = value`.
    pub fn set_propagate(&self, value: bool) {
        self.inner.propagate.store(value, Ordering::SeqCst);
    }

    /// `logger.disabled`.
    #[must_use]
    pub fn disabled(&self) -> bool {
        self.inner.disabled.load(Ordering::SeqCst)
    }

    /// `logger.disabled = value`.
    pub fn set_disabled(&self, value: bool) {
        self.inner.disabled.store(value, Ordering::SeqCst);
    }

    /// `logger.addHandler(handler)` (no duplicates).
    pub fn add_handler(&self, handler: Arc<dyn Handler>) {
        let _m = lock(manager());
        let mut hs = lock(&self.inner.handlers);
        if !hs.iter().any(|h| std::ptr::addr_eq(Arc::as_ptr(h), Arc::as_ptr(&handler))) {
            hs.push(handler);
        }
    }

    /// `logger.removeHandler(handler)`.
    pub fn remove_handler(&self, handler: &Arc<dyn Handler>) {
        let _m = lock(manager());
        let mut hs = lock(&self.inner.handlers);
        if let Some(i) = hs.iter().position(|h| std::ptr::addr_eq(Arc::as_ptr(h), Arc::as_ptr(handler))) {
            hs.remove(i);
        }
    }

    /// `logger.handlers` (a copy, like `logger.handlers[:]`).
    #[must_use]
    pub fn handlers(&self) -> Vec<Arc<dyn Handler>> {
        lock(&self.inner.handlers).clone()
    }

    /// `logger.hasHandlers()`.
    #[must_use]
    pub fn has_handlers(&self) -> bool {
        let mut cur = Some(Arc::clone(&self.inner));
        while let Some(l) = cur {
            if !lock(&l.handlers).is_empty() {
                return true;
            }
            if !l.propagate.load(Ordering::SeqCst) {
                break;
            }
            cur = l.parent();
        }
        false
    }

    /// `logger.addFilter(filter)` (no duplicates).
    pub fn add_filter(&self, filter: Arc<dyn Filter>) {
        add_filter_to(&self.inner.filters, filter);
    }

    /// `logger.removeFilter(filter)`.
    pub fn remove_filter(&self, filter: &Arc<dyn Filter>) {
        remove_filter_from(&self.inner.filters, filter);
    }

    /// `logger.filters`.
    #[must_use]
    pub fn filters(&self) -> Vec<Arc<dyn Filter>> {
        lock(&self.inner.filters).clone()
    }

    /// `logger.parent`.
    #[must_use]
    pub fn parent(&self) -> Option<Logger> {
        self.inner.parent().map(|inner| Logger { inner })
    }

    /// `logger.getChild(suffix)`.
    #[must_use]
    pub fn get_child(&self, suffix: &str) -> Logger {
        if self.inner.is_root { get_logger(suffix) } else { get_logger(&format!("{}.{suffix}", self.inner.name)) }
    }

    /// `repr(logger)`.
    #[must_use]
    pub fn repr(&self) -> String {
        let class = if self.inner.is_root { "RootLogger" } else { "Logger" };
        format!("<{class} {} ({})>", self.inner.name, get_level_name(self.get_effective_level()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pf(fmt: &str, args: PyValue) -> String {
        match percent_format(fmt, &args) {
            Ok(s) => s,
            Err(e) => format!("!{}", e.final_line()),
        }
    }

    #[test]
    fn percent_basics() {
        let t = |v: Vec<PyValue>| PyValue::Tuple(v);
        assert_eq!(pf("a %s b %d %%", t(vec![PyValue::Str("x".into()), PyValue::Int(3)])), "a x b 3 %");
        assert_eq!(pf("%5.1f|%-4d|%04d|%+d", t(vec![PyValue::Float(2.25), PyValue::Int(7), PyValue::Int(-7), PyValue::Int(5)])), "  2.2|7   |-007|+5");
        assert_eq!(pf("%#x %#o %X", t(vec![PyValue::Int(255), PyValue::Int(8), PyValue::Int(-255)])), "0xff 0o10 -FF");
        assert_eq!(pf("%d items", t(vec![PyValue::Str("x".into())])), "!TypeError: %d format: a real number is required, not str");
        assert_eq!(pf("%s %s", t(vec![PyValue::Int(1)])), "!TypeError: not enough arguments for format string");
        assert_eq!(pf("%s", t(vec![PyValue::Int(1), PyValue::Int(2)])), "!TypeError: not all arguments converted during string formatting");
        assert_eq!(pf("%q", PyValue::Int(1)), "!ValueError: unsupported format character 'q' (0x71) at index 1");
        assert_eq!(pf("abc %", t(vec![])), "!ValueError: incomplete format");
        assert_eq!(pf("%g %g %g", t(vec![PyValue::Float(1e-5), PyValue::Float(123456789.0), PyValue::Float(0.5)])), "1e-05 1.23457e+08 0.5");
    }

    #[test]
    fn logger_tree_fixup() {
        let c = get_logger("fx.b.c");
        assert_eq!(c.parent().map(|p| p.name().to_owned()).as_deref(), Some("root"));
        let a = get_logger("fx");
        assert_eq!(c.parent().map(|p| p.name().to_owned()).as_deref(), Some("fx"));
        let b = get_logger("fx.b");
        assert_eq!(c.parent(), Some(b.clone()));
        assert_eq!(b.parent(), Some(a));
        assert_eq!(get_logger("root"), get_logger(""));
    }
}
