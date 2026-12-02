// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 operations on arbitrary [`PyValue`]s: `int()` (base 10, arbitrary size,
//! Unicode digits, the 4300-digit string-conversion limit, CPython's exception texts;
//! `PyLong_AsLong` narrowing), `round(x, n)`, `format(x, ".Nf")`, iteration, `in`,
//! `len()`, `<` (for `sorted`), `dict.get` on a value, and the
//! `TypeError`/`AttributeError` texts of the failing cases.
//!
//! Moved here from `cpact_results::pyops` (consolidation pass 2) and
//! `cpact_connections::logic::pyconv` (pass 3).
//!
//! Python reference: CPython v3.11.9 `Objects/longobject.c` (`PyLong_FromUnicodeObject`,
//! `PyLong_FromString`, `long_to_decimal_string` max-digits check), `Objects/floatobject.c`
//! (`float___round___impl`, `float___trunc___impl`), `Objects/unicodeobject.c`
//! (`_PyUnicode_TransformDecimalAndSpaceToASCII`), `Objects/abstract.c` (`PyObject_Format`,
//! `PyObject_GetIter`), `Objects/object.c` (`do_richcompare`).

use std::cmp::Ordering;
use std::fmt;

use crate::py_builtins::{decimal_value as decimal_digit, float, float_from_str, int_to_float};
use crate::py_exception::PyException;
use crate::py_fmt;
use crate::py_str::is_space;
use crate::value::PyValue;

/// `sys.int_info.default_max_str_digits` (CPython 3.11).
pub const MAX_STR_DIGITS: usize = 4300;

/// `TypeError(msg)`.
pub fn type_error(msg: impl Into<String>) -> PyException {
    PyException::builtin("TypeError", msg)
}

/// `AttributeError: '<type>' object has no attribute '<attr>'`.
pub fn attribute_error(v: &PyValue, attr: &str) -> PyException {
    PyException::builtin("AttributeError", format!("'{}' object has no attribute '{attr}'", v.tp_name()))
}

/// A Python `int` of any size: sign and canonical decimal digits ("0" is never negative).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PyInt {
    neg: bool,
    digits: String,
}

impl PyInt {
    fn from_parts(neg: bool, digits: &str) -> Self {
        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            Self { neg: false, digits: "0".to_owned() }
        } else {
            Self { neg, digits: trimmed.to_owned() }
        }
    }

    pub fn from_i64(i: i64) -> Self {
        Self::from_parts(i < 0, &i.unsigned_abs().to_string())
    }

    /// The value of an `int` (or `bool`, an `int` subclass); `None` for other types.
    pub fn of(v: &PyValue) -> Option<Self> {
        match v {
            PyValue::Bool(b) => Some(Self::from_i64(i64::from(*b))),
            PyValue::Int(i) => Some(Self::from_i64(*i)),
            PyValue::BigInt(d) => Some(Self::from_big(d)),
            // CATCH-ALL: only bool/int are `isinstance(x, int)`.
            _ => None,
        }
    }

    /// A [`PyValue::BigInt`]'s decimal text.
    fn from_big(d: &str) -> Self {
        let (neg, digits) = d.strip_prefix('-').map_or((false, d), |rest| (true, rest));
        Self::from_parts(neg, digits)
    }

    /// `PyLong_AsLong(self)`: the value as `i64`.
    ///
    /// # Errors
    /// `OverflowError: Python int too large to convert to C long`.
    pub fn to_c_long(&self) -> Result<i64, PyException> {
        match self.to_value() {
            PyValue::Int(n) => Ok(n),
            // CATCH-ALL: `BigInt` (beyond i64).
            _ => Err(PyException::builtin("OverflowError", "Python int too large to convert to C long")),
        }
    }

    /// `int(f)` for a float: truncation toward zero; `None` for NaN/infinity (Python
    /// raises `ValueError`/`OverflowError`).
    pub fn from_f64_trunc(f: f64) -> Option<Self> {
        if !f.is_finite() {
            return None;
        }
        // `{:.0}` of an integral f64 prints its exact decimal value.
        let text = format!("{:.0}", f.trunc());
        let (neg, digits) = text.strip_prefix('-').map_or((false, text.as_str()), |rest| (true, rest));
        Some(Self::from_parts(neg, digits))
    }

    /// The value as a [`PyValue`] (`Int` when it fits in `i64`, else `BigInt`).
    pub fn to_value(&self) -> PyValue {
        match self.to_string().parse::<i64>() {
            Ok(i) => PyValue::Int(i),
            Err(_) => PyValue::BigInt(self.to_string()),
        }
    }

    /// `self + n` for a count.
    pub fn add_count(&self, n: usize) -> Self {
        let other = n.to_string();
        if self.neg {
            // -a + n
            match cmp_magnitude(&self.digits, &other) {
                Ordering::Greater => Self::from_parts(true, &sub_magnitude(&self.digits, &other)),
                Ordering::Equal => Self::from_i64(0),
                Ordering::Less => Self::from_parts(false, &sub_magnitude(&other, &self.digits)),
            }
        } else {
            Self::from_parts(false, &add_magnitude(&self.digits, &other))
        }
    }

    /// `str(self)` with CPython 3.11's integer string conversion limit.
    pub fn to_py_str(&self) -> Result<String, PyException> {
        if self.digits.len() > MAX_STR_DIGITS {
            return Err(PyException::builtin(
                "ValueError",
                format!(
                    "Exceeds the limit ({MAX_STR_DIGITS} digits) for integer string conversion; use \
                     sys.set_int_max_str_digits() to increase the limit"
                ),
            ));
        }
        Ok(self.to_string())
    }

    /// Exact comparison with a float (`int < float` etc.); `None` for NaN.
    pub fn cmp_f64(&self, f: f64) -> Option<Ordering> {
        if f.is_nan() {
            return None;
        }
        if f.is_infinite() {
            return Some(if f > 0.0 { Ordering::Less } else { Ordering::Greater });
        }
        let whole = Self::from_f64_trunc(f)?;
        match self.cmp(&whole) {
            Ordering::Equal => {
                let frac = f.fract();
                Some(if frac > 0.0 {
                    Ordering::Less
                } else if frac < 0.0 {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                })
            }
            other => Some(other),
        }
    }
}

impl fmt::Display for PyInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.neg {
            f.write_str("-")?;
        }
        f.write_str(&self.digits)
    }
}

impl PartialOrd for PyInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PyInt {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.neg, other.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => cmp_magnitude(&self.digits, &other.digits),
            (true, true) => cmp_magnitude(&other.digits, &self.digits),
        }
    }
}

/// Compare two canonical magnitudes (no leading zeros).
fn cmp_magnitude(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn digit_values(s: &str) -> Vec<u8> {
    s.bytes().rev().map(|b| b.wrapping_sub(b'0')).collect()
}

fn from_digit_values(mut v: Vec<u8>) -> String {
    while v.len() > 1 && v.last() == Some(&0) {
        v.pop();
    }
    v.iter().rev().map(|d| char::from(d.wrapping_add(b'0'))).collect()
}

/// `a + b` on magnitudes.
fn add_magnitude(a: &str, b: &str) -> String {
    let (x, y) = (digit_values(a), digit_values(b));
    let mut out = Vec::with_capacity(x.len().max(y.len()).saturating_add(1));
    let mut carry = 0_u8;
    for i in 0..x.len().max(y.len()) {
        let s = x.get(i).copied().unwrap_or(0).wrapping_add(y.get(i).copied().unwrap_or(0)).wrapping_add(carry);
        carry = u8::from(s >= 10);
        out.push(if s >= 10 { s.wrapping_sub(10) } else { s });
    }
    if carry > 0 {
        out.push(carry);
    }
    from_digit_values(out)
}

/// `a - b` on magnitudes with `a >= b`.
fn sub_magnitude(a: &str, b: &str) -> String {
    let (x, y) = (digit_values(a), digit_values(b));
    let mut out = Vec::with_capacity(x.len());
    let mut borrow = 0_u8;
    for (i, &xd) in x.iter().enumerate() {
        let sub = y.get(i).copied().unwrap_or(0).wrapping_add(borrow);
        if xd >= sub {
            out.push(xd.wrapping_sub(sub));
            borrow = 0;
        } else {
            out.push(xd.wrapping_add(10).wrapping_sub(sub));
            borrow = 1;
        }
    }
    from_digit_values(out)
}

/// `Py_ISSPACE` (ASCII whitespace as `PyLong_FromString` skips it).
fn is_ascii_py_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

/// Why `int(s)` failed for a `str` (base 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntStrError {
    /// `invalid literal for int() with base 10: ...`.
    Invalid,
    /// More than [`MAX_STR_DIGITS`] digits (the count, underscores excluded).
    Limit(usize),
}

/// `int(s)` for a `str` (base 10); `None` where Python raises `ValueError`.
pub fn int_from_str(s: &str) -> Option<PyInt> {
    int_from_str_checked(s).ok()
}

/// `int(s)` for a `str` (base 10), with the reason Python raises `ValueError`.
///
/// # Errors
/// [`IntStrError::Invalid`] for an invalid literal; [`IntStrError::Limit`] when a valid
/// run of digits exceeds [`MAX_STR_DIGITS`] (checked before trailing characters, as
/// `PyLong_FromString` does).
pub fn int_from_str_checked(s: &str) -> Result<PyInt, IntStrError> {
    // _PyUnicode_TransformDecimalAndSpaceToASCII: other non-ASCII characters become '?'.
    let mut ascii = String::with_capacity(s.len());
    for c in s.chars() {
        if u32::from(c) < 127 {
            ascii.push(c);
        } else if is_space(c) {
            ascii.push(' ');
        } else {
            ascii.push(decimal_digit(c).unwrap_or('?'));
        }
    }
    // PyLong_FromString(s, &end, 10)
    let body = ascii.trim_start_matches(is_ascii_py_space);
    let (neg, rest) = match body.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, body.strip_prefix('+').unwrap_or(body)),
    };
    if rest.starts_with('_') {
        return Err(IntStrError::Invalid);
    }
    let mut digits = String::with_capacity(rest.len());
    let mut prev_underscore = false;
    let mut consumed = 0_usize;
    for c in rest.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            prev_underscore = false;
        } else if c == '_' {
            if prev_underscore {
                // Only one underscore allowed.
                return Err(IntStrError::Invalid);
            }
            prev_underscore = true;
        } else {
            break;
        }
        consumed = consumed.saturating_add(1);
    }
    if prev_underscore || digits.is_empty() {
        // Trailing underscore / no digits.
        return Err(IntStrError::Invalid);
    }
    if digits.len() > MAX_STR_DIGITS {
        return Err(IntStrError::Limit(digits.len()));
    }
    // Trailing whitespace only (a NUL ends the C string: `end != buffer + buflen`).
    let tail: String = rest.chars().skip(consumed).collect();
    if !tail.trim_start_matches(is_ascii_py_space).is_empty() {
        return Err(IntStrError::Invalid);
    }
    Ok(PyInt::from_parts(neg, &digits))
}

/// `int(x)` with CPython 3.11's exceptions: `ValueError` (invalid literal, quoting at
/// most 200 characters of `repr(x)`; the 4300-digit limit; float NaN), `OverflowError`
/// (float infinity), `TypeError` (other types).
///
/// # Errors
/// What `int(x)` raises.
pub fn int(v: &PyValue) -> Result<PyInt, PyException> {
    match v {
        PyValue::Bool(b) => Ok(PyInt::from_i64(i64::from(*b))),
        PyValue::Int(i) => Ok(PyInt::from_i64(*i)),
        PyValue::BigInt(d) => Ok(PyInt::from_big(d)),
        PyValue::Float(f) => {
            if f.is_nan() {
                return Err(PyException::builtin("ValueError", "cannot convert float NaN to integer"));
            }
            PyInt::from_f64_trunc(*f)
                .ok_or_else(|| PyException::builtin("OverflowError", "cannot convert float infinity to integer"))
        }
        PyValue::Str(s) => int_from_str_checked(s).map_err(|e| match e {
            IntStrError::Invalid => {
                // "invalid literal for int() with base %d: %.200R"
                let shown: String = py_fmt::str_repr(s).chars().take(200).collect();
                PyException::builtin("ValueError", format!("invalid literal for int() with base 10: {shown}"))
            }
            IntStrError::Limit(n) => PyException::builtin(
                "ValueError",
                format!(
                    "Exceeds the limit ({MAX_STR_DIGITS} digits) for integer string conversion: value has {n} \
                     digits; use sys.set_int_max_str_digits() to increase the limit"
                ),
            ),
        }),
        // CATCH-ALL: None, containers, dates: `int()` argument type error.
        _ => Err(type_error(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            v.tp_name()
        ))),
    }
}

/// `int(x)` narrowed to a C `long` (`PyLong_AsLong`), for values the port stores as
/// `i64` (ports, counts, timeouts).
///
/// # Errors
/// What `int(x)` raises; `OverflowError: Python int too large to convert to C long`.
pub fn int_c_long(v: &PyValue) -> Result<i64, PyException> {
    int(v)?.to_c_long()
}

/// `int(x)`; `None` where Python raises (every caller in `result_builder.py` catches).
pub fn py_int(v: &PyValue) -> Option<PyInt> {
    int(v).ok()
}

/// `d.get(key)` on a value that must be a dict.
///
/// # Errors
/// `AttributeError: '<type>' object has no attribute 'get'` for non-dicts.
pub fn dict_get<'a>(d: &'a PyValue, key: &str) -> Result<Option<&'a PyValue>, PyException> {
    match d {
        PyValue::Dict(m) => Ok(m.get(&crate::value::StrKey(key))),
        // CATCH-ALL: only dicts have `.get`.
        _ => Err(attribute_error(d, "get")),
    }
}

/// `int(float(s))` for a `str`; `None` where Python raises.
pub fn int_of_float_str(s: &str) -> Option<PyInt> {
    float_from_str(s).and_then(PyInt::from_f64_trunc)
}

/// `round(x, ndigits)` for `ndigits >= 0`.
pub fn py_round(v: &PyValue, ndigits: usize) -> Result<PyValue, PyException> {
    match v {
        PyValue::Float(f) => Ok(PyValue::Float(py_fmt::round(*f, ndigits))),
        // int.__round__ returns an exact int (bool included: round(True, 3) == 1).
        PyValue::Bool(b) => Ok(PyValue::Int(i64::from(*b))),
        PyValue::Int(_) | PyValue::BigInt(_) => Ok(v.clone()),
        // CATCH-ALL: no other type defines __round__.
        _ => Err(type_error(format!("type {} doesn't define __round__ method", v.tp_name()))),
    }
}

/// `format(x, f".{precision}f")` (an f-string `{x:.Nf}`).
pub fn format_fixed_value(v: &PyValue, precision: usize) -> Result<String, PyException> {
    match v {
        PyValue::Float(f) => Ok(py_fmt::format_fixed(*f, precision)),
        PyValue::Bool(b) => Ok(py_fmt::format_fixed(if *b { 1.0 } else { 0.0 }, precision)),
        PyValue::Int(i) => Ok(py_fmt::format_fixed(int_to_float(*i), precision)),
        PyValue::BigInt(_) => {
            let f = float(v).map_err(|e| PyException::builtin(e.python_type(), e.to_string()))?;
            Ok(py_fmt::format_fixed(f, precision))
        }
        PyValue::Str(_) => {
            Err(PyException::builtin("ValueError", "Unknown format code 'f' for object of type 'str'"))
        }
        // date.__format__(fmt) is self.strftime(fmt): ".Nf" has no directive.
        PyValue::Date(_) | PyValue::DateTime(_) => Ok(format!(".{precision}f")),
        PyValue::None | PyValue::List(_) | PyValue::Tuple(_) | PyValue::Dict(_) => {
            Err(type_error(format!("unsupported format string passed to {}.__format__", v.tp_name())))
        }
    }
}

/// `list(x)` / `for item in x`: list and tuple items, dict keys, str characters.
pub fn py_iter(v: &PyValue) -> Result<Vec<PyValue>, PyException> {
    match v {
        PyValue::List(items) | PyValue::Tuple(items) => Ok(items.clone()),
        PyValue::Dict(d) => Ok(d.keys().map(|k| k.0.clone()).collect()),
        PyValue::Str(s) => Ok(s.chars().map(|c| PyValue::Str(c.to_string())).collect()),
        // CATCH-ALL: scalars are not iterable.
        _ => Err(type_error(format!("'{}' object is not iterable", v.tp_name()))),
    }
}

/// `sep.join(iterable)`: the items of `iterable` (list/tuple items, dict keys, str
/// characters) must all be `str`.
///
/// # Errors
/// `TypeError: can only join an iterable` for a scalar; `TypeError: sequence item N:
/// expected str instance, <type> found` for a non-`str` item.
pub fn py_str_join(sep: &str, iterable: &PyValue) -> Result<String, PyException> {
    let items = py_iter(iterable).map_err(|_| type_error("can only join an iterable"))?;
    let mut parts: Vec<&str> = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        match item {
            PyValue::Str(x) => parts.push(x.as_str()),
            // CATCH-ALL: every non-str item is rejected.
            other => {
                return Err(type_error(format!("sequence item {i}: expected str instance, {} found", other.tp_name())));
            }
        }
    }
    Ok(parts.join(sep))
}

/// `x in container` for a container that is not a dict (dict membership is a key lookup).
pub fn py_contains(container: &PyValue, x: &PyValue) -> Result<bool, PyException> {
    match container {
        PyValue::List(items) | PyValue::Tuple(items) => Ok(items.iter().any(|i| i == x)),
        PyValue::Dict(d) => Ok(d.keys().any(|k| &k.0 == x)),
        PyValue::Str(s) => match x {
            PyValue::Str(needle) => Ok(s.contains(needle.as_str())),
            other => Err(type_error(format!("'in <string>' requires string as left operand, not {}", other.tp_name()))),
        },
        // CATCH-ALL: scalars are not containers.
        _ => Err(type_error(format!("argument of type '{}' is not iterable", container.tp_name()))),
    }
}

fn number_cmp(a: &PyValue, b: &PyValue) -> Option<Option<Ordering>> {
    let int = PyInt::of;
    match (a, b) {
        (PyValue::Float(x), PyValue::Float(y)) => Some(x.partial_cmp(y)),
        (PyValue::Float(x), other) => int(other).map(|i| i.cmp_f64(*x).map(Ordering::reverse)),
        (other, PyValue::Float(y)) => int(other).map(|i| i.cmp_f64(*y)),
        (x, y) => match (int(x), int(y)) {
            (Some(i), Some(j)) => Some(Some(i.cmp(&j))),
            // CATCH-ALL: not both numbers.
            _ => None,
        },
    }
}

/// Python `a < b` (`do_richcompare` with `Py_LT`) for the value types CPACT data holds.
pub fn py_lt(a: &PyValue, b: &PyValue) -> Result<bool, PyException> {
    if let Some(ord) = number_cmp(a, b) {
        return Ok(ord == Some(Ordering::Less));
    }
    match (a, b) {
        (PyValue::Str(x), PyValue::Str(y)) => Ok(x < y),
        (PyValue::List(x), PyValue::List(y)) | (PyValue::Tuple(x), PyValue::Tuple(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                if p != q {
                    return py_lt(p, q);
                }
            }
            Ok(x.len() < y.len())
        }
        (PyValue::Date(x), PyValue::Date(y)) => Ok(x < y),
        // CATCH-ALL: every other pair has no ordering in Python.
        _ => Err(type_error(format!(
            "'<' not supported between instances of '{}' and '{}'",
            a.tp_name(),
            b.tp_name()
        ))),
    }
}

/// `len(x)`.
pub fn py_len(v: &PyValue) -> Result<usize, PyException> {
    match v {
        PyValue::Str(s) => Ok(crate::py_str::len(s)),
        PyValue::List(items) | PyValue::Tuple(items) => Ok(items.len()),
        PyValue::Dict(d) => Ok(d.len()),
        // CATCH-ALL: scalars have no len().
        _ => Err(type_error(format!("object of type '{}' has no len()", v.tp_name()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_parsing_follows_cpython() {
        let p = |s: &str| int_from_str(s).map(|i| i.to_string());
        assert_eq!(p(" \u{0663}_4 ").as_deref(), Some("34"));
        assert_eq!(p("1\u{85}").as_deref(), Some("1"));
        assert_eq!(p("-007").as_deref(), Some("-7"));
        assert_eq!(p("-0").as_deref(), Some("0"));
        assert_eq!(p("+_1"), None);
        assert_eq!(p("1__2"), None);
        assert_eq!(p("1_"), None);
        assert_eq!(p("\x1c1"), None);
        assert_eq!(p(""), None);
        assert_eq!(p(&"9".repeat(4301)), None);
        assert_eq!(int_of_float_str("1e3").map(|i| i.to_string()).as_deref(), Some("1000"));
        assert_eq!(int_of_float_str("-2.9").map(|i| i.to_string()).as_deref(), Some("-2"));
        assert_eq!(int_of_float_str("nan"), None);
        assert_eq!(int_of_float_str("inf"), None);
    }

    #[test]
    fn big_arithmetic() {
        let big = int_from_str(&"9".repeat(30)).unwrap();
        assert_eq!(big.add_count(1).to_string(), format!("1{}", "0".repeat(30)));
        assert_eq!(PyInt::from_i64(-5).add_count(3).to_string(), "-2");
        assert_eq!(PyInt::from_i64(-5).add_count(5).to_string(), "0");
        assert_eq!(PyInt::from_i64(-5).add_count(12).to_string(), "7");
        assert_eq!(PyInt::from_i64(i64::MAX).add_count(1).to_value(), PyValue::BigInt("9223372036854775808".into()));
        let limit = int_from_str(&"9".repeat(4300)).unwrap().add_count(1);
        assert!(limit.to_py_str().is_err());
        assert!(PyInt::from_i64(-3) < PyInt::from_i64(2));
        assert!(PyInt::from_i64(-30) < PyInt::from_i64(-4));
        assert_eq!(PyInt::from_i64(2).cmp_f64(2.5), Some(Ordering::Less));
        assert_eq!(PyInt::from_i64(-2).cmp_f64(-2.5), Some(Ordering::Greater));
        assert_eq!(PyInt::from_i64(3).cmp_f64(3.0), Some(Ordering::Equal));
    }

    #[test]
    fn int_errors_match_cpython() {
        // Expected texts: CPython 3.11.9 `str(exc)` (oracle).
        let s = |x: &str| PyValue::Str(x.into());
        let line = |v: PyValue| int(&v).unwrap_err().final_line();
        assert_eq!(int_c_long(&s(" 2_2 ")).unwrap(), 22);
        assert_eq!(int_c_long(&PyValue::Float(-2.9)).unwrap(), -2);
        assert_eq!(int_c_long(&PyValue::Bool(true)).unwrap(), 1);
        assert_eq!(int_c_long(&s("\u{0663}")).unwrap(), 3);
        assert_eq!(int_c_long(&s("\u{2000}1\u{2000}")).unwrap(), 1);
        assert_eq!(line(s("2.5")), "ValueError: invalid literal for int() with base 10: '2.5'");
        assert_eq!(line(s("1\0")), "ValueError: invalid literal for int() with base 10: '1\\x00'");
        for bad in ["_1", "1_", " ", "", "+", "-_1", "1 2", "\x1c1", "1\x1c", "1__2"] {
            assert_eq!(line(s(bad)), format!("ValueError: invalid literal for int() with base 10: {}", py_fmt::str_repr(bad)));
        }
        let long = line(s(&"x".repeat(300)));
        assert_eq!(long.len(), "ValueError: ".len() + 240);
        assert!(long.ends_with('x'));
        assert_eq!(line(s(&"'".repeat(120))).len(), "ValueError: ".len() + 162);
        let limit = "ValueError: Exceeds the limit (4300 digits) for integer string conversion: value has 4301 digits; \
                     use sys.set_int_max_str_digits() to increase the limit";
        for over in [
            "9".repeat(4301),
            format!("{}x", "9".repeat(4301)),
            format!("{}\u{e9}", "9".repeat(4301)),
            format!("{}\0x", "9".repeat(4301)),
            format!("-{}", "9".repeat(4301)),
            "0".repeat(4301),
            vec!["9"; 4301].join("_"),
            "\u{0663}".repeat(4301),
        ] {
            assert_eq!(line(s(&over)), limit);
        }
        assert!(line(s(&format!("{}_", "9".repeat(4301)))).starts_with("ValueError: invalid literal"));
        assert!(line(s(&format!("_{}", "9".repeat(4301)))).starts_with("ValueError: invalid literal"));
        assert!(line(s(&format!("\u{e9}{}", "9".repeat(4301)))).starts_with("ValueError: invalid literal"));
        assert_eq!(int(&s(&"9".repeat(4300))).unwrap().to_string().len(), 4300);
        assert_eq!(line(PyValue::Float(f64::INFINITY)), "OverflowError: cannot convert float infinity to integer");
        assert_eq!(line(PyValue::Float(f64::NAN)), "ValueError: cannot convert float NaN to integer");
        assert_eq!(
            line(PyValue::None),
            "TypeError: int() argument must be a string, a bytes-like object or a real number, not 'NoneType'"
        );
        assert_eq!(
            int_c_long(&PyValue::Float(1e30)).unwrap_err().final_line(),
            "OverflowError: Python int too large to convert to C long"
        );
        assert_eq!(int(&PyValue::Float(1e30)).unwrap().to_string(), "1000000000000000019884624838656");
        assert_eq!(dict_get(&PyValue::None, "a").unwrap_err().message, "'NoneType' object has no attribute 'get'");
    }

    #[test]
    fn rounding_and_formatting() {
        assert_eq!(py_round(&PyValue::Bool(true), 3).unwrap(), PyValue::Int(1));
        assert!(matches!(py_round(&PyValue::Float(1.23456), 3).unwrap(), PyValue::Float(f) if f == 1.235));
        assert_eq!(py_round(&PyValue::None, 3).unwrap_err().message, "type NoneType doesn't define __round__ method");
        assert_eq!(format_fixed_value(&PyValue::Int(3), 2).unwrap(), "3.00");
        assert_eq!(
            format_fixed_value(&PyValue::Str("x".into()), 2).unwrap_err().message,
            "Unknown format code 'f' for object of type 'str'"
        );
        assert_eq!(
            format_fixed_value(&PyValue::None, 2).unwrap_err().message,
            "unsupported format string passed to NoneType.__format__"
        );
    }

    #[test]
    fn ordering() {
        let t = |a: PyValue, b: PyValue| PyValue::Tuple(vec![a, b]);
        let s = |x: &str| PyValue::Str(x.into());
        assert!(py_lt(&t(s("a"), PyValue::Int(1)), &t(s("b"), PyValue::Int(0))).unwrap());
        assert_eq!(
            py_lt(&t(PyValue::Int(1), s("x")), &t(s("a"), s("y"))).unwrap_err().message,
            "'<' not supported between instances of 'int' and 'str'"
        );
        assert!(py_lt(&PyValue::Int(1), &PyValue::Float(1.5)).unwrap());
        assert!(!py_lt(&PyValue::Float(f64::NAN), &PyValue::Int(1)).unwrap());
    }
}
